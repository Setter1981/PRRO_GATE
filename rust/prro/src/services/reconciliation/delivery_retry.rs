//! «Передати ще раз» — the operator's action that sends an offline document the drain holds once
//! more (bd `PRRO_GATE-frt` part 3, operator decision 2026-12-21).
//!
//! A document of the offline backlog is HELD by the drain — `SENDING`, its reservation
//! `OUTCOME_OBSERVED` + `PENDING_APPLY`, the node `STOP_MODE` — and the tax service does NOT hold
//! it: a definite refusal whose cause lay outside the document and was removed by support (the
//! register's registration, the cashier's key not yet entered at the tax service, …), or a lost
//! answer / `-3` / a send that never left, the tax service's latest check still the document's
//! predecessor. Before this action the only move left was `NotAcceptedOffline`, which throws the
//! document and everything after it away. (Since slice E2 the automatic resolver sends a
//! TRANSIENT drain hold again by itself, at most three wire attempts in all; a definite refusal's
//! hold, and a transient one past those three, stay this action's.)
//!
//! One implementation ([`retry_delivery`]) behind two entrances through the service's action runner
//! (`operator_actions::ActionRunner`, which carries the register's tax-service client):
//! `prro admin retry-delivery --fn <FN>` and the maintenance page's «Передати ще раз». The caller
//! holds the register's write lease; every wire call is made outside every write transaction.
//!
//! * **Step 1 — the checks** ([`check`], reads only; a refusal writes one WARNING
//!   [`RETRY_REFUSED_EVENT`] row and nothing else): T1 `NOT_A_DRAIN_HOLD` — the register's live
//!   offline session is the drain hold's (`DRAINING`, or `OPEN` after an interrupted drain —
//!   `held_resolution::DRAIN_HOLD_SESSION_STATES`, bd `PRRO_GATE-e69` step 3; the action runner
//!   restores the classic stop first on an interrupted register) and the node's active
//!   reservation (current generation,
//!   `OUTCOME_OBSERVED` + `PENDING_APPLY`) is an OFFLINE document of that session resting `SENDING`
//!   (the session's END and every online document are refused here); T2 `NODE_MODE` — the node is
//!   `STOP_MODE` (a `BLOCKED` register has `recheck-tip`); T3 `CLASS_NOT_RETRIED` — the hold's
//!   routing class is one of [`RETRIED_CLASSES`]; T4 `RESTORED_HOLD` — not a hold boot rebuilt
//!   around a lost `node_state` row (NC-03).
//! * **Step 2 — where the tax service's chain ends**: the automatic resolver's own question and
//!   classification (`last_chk_probe::probe` + `held_resolution::decide`). Our document already
//!   there → nothing is sent, the document is accepted with the tax service's id; its predecessor
//!   (for the register's first document: no document at all) → step 3; no answer → "ask later",
//!   nothing written above Info; anything else → refused `CHAIN_POSITION_UNKNOWN`, nothing sent.
//! * **Step 3 — the re-send** through the EXISTING door, `stage_send::resend_held`, under the
//!   operator's authority (`ResendAuthority::Operator`): the same stored bytes (checked against the
//!   first send's envelope hash), no seed check, no cap of three, the minimum gap kept. The door
//!   records the attempt, its intent and result rows, and one CRITICAL
//!   [`OPERATOR_DELIVERY_RETRY_EVENT`] row with the result.
//! * **Step 4 — the answer**: an id → accepted with it; "I already hold exactly this" (`-12` naming
//!   the document's own hash) → `lastChk` and `decide` once more, only our document resolves;
//!   refused again → NOTHING changes (the hold, the node, the shifts; the reservation's evidence
//!   stays the first attempt's); no answer → the hold stays, "try again later" — the next press
//!   starts at step 2, which tells whether that attempt reached the tax service.
//!
//! An acceptance is THE acceptance the automatic resolver makes
//! (`held_resolution::accept_with_tax_service_id`: the operator-completion orchestrator with
//! `Accepted { the tax service's id }` and a CRITICAL [`RETRY_ACCEPTED_EVENT`] row saying where the
//! id came from, one transaction), the actor being the operator, then part 1's resume
//! (`delivery_resume::resume_after_ruling`): the shifts return to their states before the stop and
//! the drain's next tick carries on. Part 2's question is not asked: the id is the tax service's own.
//!
//! Nothing in the drain changes; no document-state edge is added; no reservation is minted
//! (migration 035's call-once index stays whole); the chain seed, the lnd, the bytes, the session
//! and every other document are untouched.
//!
//! **Crash points.** Before tx A of the door: nothing written. Inside tx A: rolled back. After tx A
//! (the attempt's trace row open, nothing on the wire or the request in flight): the hold is as it
//! was with one attempt spent; boot's orphan scanner closes the row, and the next press's step 2
//! tells whether the tax service took it (our document there → accepted without a send). After the
//! wire, before tx B: the same. After tx B, before the acceptance: the same — the next press finds
//! our document in `lastChk`. After the acceptance, before the resume: the ruling stands;
//! `prro admin resume-delivery` (or the page's «Продовжити передачу») resumes.

use sqlx::{SqliteConnection, SqlitePool};

use super::delivery_resume::{resume_after_ruling, DeliveryResumeOutcome, ResumeError};
use super::held_resolution::{
    self, decide, held_predecessor, Decision, KeepReason, NC03_RESTORED_EVENT, PROOF_LAST_CHK,
    PROOF_RESEND_ANSWER, PROOF_RESEND_DUPLICATE_REFUSAL,
};
use super::last_chk_probe;
use crate::db::models::enums::Severity;
use crate::db::models::ids::DocumentId;
use crate::db::repositories::audit_log;
use crate::db::repositories::delivery_reservation::{
    ResendAuthority, ReservationId, RESTING_HOLD_FROM_WHERE,
};
use crate::services::time_budget::Clock;
use crate::services::write_path::stage_send::{self, ResendVerdict};
use crate::services::write_path::types::hex_encode_lower as hex_lower;
use crate::transports::dps::channel::DpsChannel;
use crate::transports::dps::dto::CheckSignBlob;

/// The CRITICAL row of a press that sent something (entity `delivery_reservation`), written by the
/// door with the result: the actor, the document's lnd and type, the wire attempt, the verdict, the
/// id or the code.
pub const OPERATOR_DELIVERY_RETRY_EVENT: &str = "OPERATOR_DELIVERY_RETRY";
/// The CRITICAL row of the acceptance (entity `delivery_reservation`), in the completion's
/// transaction: the tax service's id and where it came from (`proof`).
pub const RETRY_ACCEPTED_EVENT: &str = "DELIVERY_RETRY_ACCEPTED";
/// The WARNING row of a refusal (entity `node_state`, the register).
pub const RETRY_REFUSED_EVENT: &str = "DELIVERY_RETRY_REFUSED";

/// The routing classes of a drain hold this action sends again (T3) — one definition, read by the
/// checks and by the door's permit (`delivery_reservation::authorize_resend`). A drain hold can
/// carry (`prro_domain::delivery::classify`, and `delivery_reservation::record_outcome`, which
/// stops the register for every held offline outcome):
///
/// * `TransientRetry` — ALLOWED: a lost answer (`NoResponse`: timeout, cancelled, the call failed
///   without a trusted envelope), a send that never left (`LocalHandshakeFailure`, held for an
///   offline document), `-3` (`SaveError`). Step 2 tells whether the tax service took it.
/// * `TerminalReject` — ALLOWED: a definite refusal (`-1`, `-5`, `-7`…`-10`, `-16`, `-2`/`-15` on a
///   non-closing document). A cause outside the document can be removed; a cause inside it is
///   refused again, which changes nothing. `-11` (the 168-hour limit) is this class too, but its
///   node is `BLOCKED`: T2 refuses it.
/// * `FnConfigError` — ALLOWED: `-13` / `-14`, the register or the cashier's key not registered at
///   the tax service — the case this action is for once support has registered it.
/// * `OperatorEscalation` — ALLOWED: `-6` (the previous Z report missing), a definite refusal with
///   no ruling or tool of its own.
/// * `MacRecovery` — REFUSED: `-12`, the chain mismatch, has its own ruling (`MacReseed`).
/// * `ProbeRequired` — REFUSED: an answer whose verdict cannot be read (`-4` / unknown codes,
///   `-2`/`-15` on a closing document, a missing status, OK without an id, a remote status) — the
///   resolver does not send these again either; when in doubt, refused.
/// * `WrapperBug` — REFUSED: a signing failure before the send; it never rests as a hold (the
///   preflight outcome is applied at once), and our own defect is never sent blindly.
/// * `DrainChainSettleRetry` (decode-only legacy tag) and no class — REFUSED.
pub(crate) const RETRIED_CLASSES: &[&str] = &[
    "TransientRetry",
    "TerminalReject",
    "FnConfigError",
    "OperatorEscalation",
];

/// The held document step 1 found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Hold {
    pub reservation_id: ReservationId,
    pub document_id: DocumentId,
    pub lnd: i64,
    pub doc_type: String,
    pub routing_class: Option<String>,
    unsigned_xml_sha256: [u8; 32],
    previous_hash: Option<Vec<u8>>,
}

/// Why the action did not send or did not accept — each with a stable [`code`](Self::code), a
/// sentence saying what to do, and its exit code.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RetryRefused {
    /// T1 — not an offline document of the session being delivered, held for a ruling.
    NotADrainHold { why: String },
    /// T2 — the node is not `STOP_MODE`.
    NodeMode { mode: String },
    /// T3 — the hold's routing class is not one this action sends again.
    ClassNotRetried { class: Option<String> },
    /// T4 — boot rebuilt the register's `node_state` around this hold (NC-03).
    RestoredHold,
    /// Step 2 — the tax service's latest check is neither the held document nor its predecessor.
    ChainPositionUnknown { shown: String },
    /// Step 4 — the tax service refused the document again.
    RefusedAgain { code: Option<i32>, text: String },
    /// Step 3 — the door refused to send (the stored bytes differ from the first send's, the signed
    /// file is missing, …).
    NotPermitted { why: String },
    /// Step 2 — the tax service could not be asked.
    TaxServiceUnavailable { reason: String },
    /// Step 3 — the newest attempt may still be in flight: wait.
    TooSoon { wait_secs: i64 },
    /// Step 4 — no answer to the re-send.
    NoAnswer { detail: String },
    /// Step 4 — refused as a copy of our document, but `lastChk` does not show it.
    CopyNotShown { after: String },
    /// The tax service accepted, but the acceptance could not be stored now.
    NotStored { why: String },
}

impl RetryRefused {
    /// The stable code.
    pub fn code(&self) -> &'static str {
        match self {
            Self::NotADrainHold { .. } => "DELIVERY_RETRY_NOT_A_DRAIN_HOLD",
            Self::NodeMode { .. } => "DELIVERY_RETRY_NODE_MODE",
            Self::ClassNotRetried { .. } => "DELIVERY_RETRY_CLASS_NOT_RETRIED",
            Self::RestoredHold => "DELIVERY_RETRY_RESTORED_HOLD",
            Self::ChainPositionUnknown { .. } => "DELIVERY_RETRY_CHAIN_POSITION_UNKNOWN",
            Self::RefusedAgain { .. } => "DELIVERY_RETRY_REFUSED_AGAIN",
            Self::NotPermitted { .. } => "DELIVERY_RETRY_NOT_PERMITTED",
            Self::TaxServiceUnavailable { .. } => "DELIVERY_RETRY_TAX_SERVICE_UNAVAILABLE",
            Self::TooSoon { .. } => "DELIVERY_RETRY_TOO_SOON",
            Self::NoAnswer { .. } => "DELIVERY_RETRY_NO_ANSWER",
            Self::CopyNotShown { .. } => "DELIVERY_RETRY_COPY_NOT_SHOWN",
            Self::NotStored { .. } => "DELIVERY_RETRY_NOT_STORED",
        }
    }

    /// What the operator reads: one sentence, and what to do.
    pub fn message(&self) -> String {
        match self {
            Self::NotADrainHold { why } => format!(
                "{why} — this action sends again only an offline document the drain holds for a \
                 ruling; nothing was sent"
            ),
            Self::NodeMode { mode } => format!(
                "the register is {mode}, not STOP_MODE — a BLOCKED register has recheck-tip; nothing \
                 was sent"
            ),
            Self::ClassNotRetried { class } => format!(
                "the held document's outcome ({}) is not one sent again by this action (a chain \
                 mismatch has its own ruling, mac-reseed; an unreadable answer is ruled after \
                 check-held); nothing was sent",
                class.as_deref().unwrap_or("none recorded")
            ),
            Self::RestoredHold => "the register's state was rebuilt at the start around this hold \
                 — contact support; nothing was sent"
                .to_string(),
            Self::ChainPositionUnknown { shown } => format!(
                "the tax service's latest document is not where this one would follow it ({shown}) \
                 — check the register in the taxpayer's cabinet; nothing was sent"
            ),
            Self::RefusedAgain { code, text } => format!(
                "the tax service refused the document again ({}: {text}) — nothing was changed; \
                 remove the cause and press again",
                code.map(|c| c.to_string())
                    .unwrap_or_else(|| "no code".to_string())
            ),
            Self::NotPermitted { why } => {
                format!("the document was not sent ({why}) — contact support")
            }
            Self::TaxServiceUnavailable { reason } => format!(
                "the tax service could not be asked where its chain ends ({reason}) — nothing was \
                 sent; try again later"
            ),
            Self::TooSoon { wait_secs } => format!(
                "the previous attempt may still be on its way to the tax service — wait {wait_secs} \
                 s and press again; nothing was sent"
            ),
            Self::NoAnswer { detail } => format!(
                "the tax service did not answer the re-send ({detail}) — the document stays held; \
                 press again later: the tax service will be asked first whether it got it"
            ),
            Self::CopyNotShown { after } => format!(
                "the tax service says it already holds this document, but its latest check does not \
                 show it ({after}) — the document stays held; press again later"
            ),
            Self::NotStored { why } => format!(
                "the tax service accepted the document, but the acceptance could not be stored now \
                 ({why}) — press again: the tax service will be asked first"
            ),
        }
    }

    /// The command line's exit code: 64 — a precondition (T1–T4); 65 — the tax service's answer
    /// does not allow it; 75 — ask again later.
    pub fn exit_code(&self) -> i32 {
        match self {
            Self::NotADrainHold { .. }
            | Self::NodeMode { .. }
            | Self::ClassNotRetried { .. }
            | Self::RestoredHold => 64,
            Self::ChainPositionUnknown { .. }
            | Self::RefusedAgain { .. }
            | Self::NotPermitted { .. } => 65,
            Self::TaxServiceUnavailable { .. }
            | Self::TooSoon { .. }
            | Self::NoAnswer { .. }
            | Self::CopyNotShown { .. }
            | Self::NotStored { .. } => 75,
        }
    }

    /// A refusal recorded with its own WARNING [`RETRY_REFUSED_EVENT`] row. The others write
    /// nothing above Info, or have the door's rows as their record (a press that sent something).
    fn recorded(&self) -> bool {
        matches!(
            self,
            Self::NotADrainHold { .. }
                | Self::NodeMode { .. }
                | Self::ClassNotRetried { .. }
                | Self::RestoredHold
                | Self::ChainPositionUnknown { .. }
                | Self::NotPermitted { .. }
        )
    }
}

/// Not done: refused (nothing changed but its row, or the attempt's rows), or a fault.
#[derive(Debug, thiserror::Error)]
pub enum RetryError {
    #[error("delivery retry not done ({}): {}", .0.code(), .0.message())]
    Refused(RetryRefused),
    #[error("delivery retry: {0}")]
    Internal(#[from] anyhow::Error),
}

impl From<sqlx::Error> for RetryError {
    fn from(e: sqlx::Error) -> Self {
        Self::Internal(e.into())
    }
}

/// A press that ended with the document accepted.
#[derive(Debug)]
pub struct Retried {
    pub fiscal_number: String,
    pub reservation_id_hex: String,
    pub lnd: i64,
    pub doc_type: String,
    /// The tax service's own id for the document.
    pub server_fiscal_no: String,
    /// The wire attempt this press made (the first send was 1); `None` — nothing was sent, the
    /// tax service already had the document.
    pub sent: Option<i64>,
    /// Where the id came from: `last_chk`, `resend_answer`, `resend_duplicate_refusal`.
    pub proof: &'static str,
    /// Part 1's resume after the acceptance (`None`: nothing to resume, e.g. after a lost answer).
    pub delivery_resume: Option<DeliveryResumeOutcome>,
}

impl Retried {
    /// What `prro admin retry-delivery` prints first.
    pub fn report_line(&self) -> String {
        format!(
            "ADMIN_RETRY_DELIVERY OK fiscal_number={} reservation_id={} lnd={} doc_type={} \
             server_fiscal_no={} sent={} proof={}",
            self.fiscal_number,
            self.reservation_id_hex,
            self.lnd,
            self.doc_type,
            self.server_fiscal_no,
            match self.sent {
                Some(attempt) => format!("wire_attempt_{attempt}"),
                None => "no_the_tax_service_already_had_it".to_string(),
            },
            self.proof
        )
    }
}

/// A held offline document: reservation, document, lnd, type, routing class, content hash,
/// previous hash, offline origin, its session, the node's mode, restored by NC-03.
type HoldRow = (
    Vec<u8>,
    Vec<u8>,
    i64,
    String,
    Option<String>,
    Option<Vec<u8>>,
    Option<Vec<u8>>,
    bool,
    Option<Vec<u8>>,
    String,
    bool,
);

/// Step 1 — T1…T4 (module docs), in that order, on one connection. Reads only.
pub async fn check(
    conn: &mut SqliteConnection,
    fiscal_number: &str,
) -> sqlx::Result<Result<Hold, RetryRefused>> {
    let not_a_hold = |why: String| Ok(Err(RetryRefused::NotADrainHold { why }));
    // T1 — the register's one live offline session is the drain hold's (`ux_offline_active`
    // allows one): DRAINING, or OPEN after an interrupted drain — the one definition,
    // `held_resolution::DRAIN_HOLD_SESSION_STATES`…
    let sessions: Vec<(Vec<u8>, String)> = sqlx::query_as(
        "SELECT offline_session_id, state FROM offline_sessions \
         WHERE fiscal_number = ? AND state IN ('OPENING','OPEN','DRAINING') ORDER BY rowid",
    )
    .bind(fiscal_number)
    .fetch_all(&mut *conn)
    .await?;
    let session_id = match sessions.as_slice() {
        [(id, state)] if held_resolution::DRAIN_HOLD_SESSION_STATES.contains(&state.as_str()) => {
            id.clone()
        }
        [] => return not_a_hold("the register has no offline session being delivered".into()),
        [(_, state)] => return not_a_hold(format!("the register's offline session is {state}")),
        many => {
            return not_a_hold(format!(
                "the register has {} live offline sessions",
                many.len()
            ))
        }
    };
    // …the node's active reservation (current generation) awaits the ruling, its document
    // `SENDING`…
    let row: Option<HoldRow> = sqlx::query_as(&format!(
        "SELECT dr.reservation_id, fd.document_id, fd.lnd, fd.doc_type, dr.routing_class, \
                fd.unsigned_xml_sha256, fd.previous_hash, fd.offline_fiscal_no IS NOT NULL, \
                fd.offline_session_id, ns.mode, \
                EXISTS(SELECT 1 FROM audit_log a WHERE a.event_type = ? \
                         AND a.entity_id = dr.fiscal_number \
                         AND json_extract(a.event_payload_json, '$.restored_reservation_id') \
                             = lower(hex(dr.reservation_id))) \
         {RESTING_HOLD_FROM_WHERE} AND dr.fiscal_number = ?"
    ))
    .bind(NC03_RESTORED_EVENT)
    .bind(fiscal_number)
    .fetch_optional(&mut *conn)
    .await?;
    let Some((
        reservation,
        document,
        lnd,
        doc_type,
        routing_class,
        unsigned,
        previous_hash,
        offline,
        document_session,
        mode,
        restored,
    )) = row
    else {
        return not_a_hold("no document of the register is held for a ruling".into());
    };
    // …an OFFLINE document of that session (the END and every online document are not).
    if !offline {
        return not_a_hold(format!(
            "the held document (lnd {lnd}, {doc_type}) was issued online — it has its own rulings"
        ));
    }
    if document_session.as_deref() != Some(session_id.as_slice()) {
        return not_a_hold(format!(
            "the held document (lnd {lnd}, {doc_type}) is not a document of the offline session \
             being delivered"
        ));
    }
    let to_arr = |what: &str, bytes: &[u8]| -> sqlx::Result<[u8; 16]> {
        <[u8; 16]>::try_from(bytes).map_err(|_| sqlx::Error::Decode(format!("{what} != 16").into()))
    };
    let Some(unsigned_xml_sha256) = unsigned.and_then(|v| <[u8; 32]>::try_from(v.as_slice()).ok())
    else {
        return not_a_hold(format!(
            "the held document (lnd {lnd}, {doc_type}) has no content hash"
        ));
    };
    // T2 — the node stopped over its hold.
    if mode != "STOP_MODE" {
        return Ok(Err(RetryRefused::NodeMode { mode }));
    }
    // T3 — a class this action sends again.
    if !routing_class
        .as_deref()
        .is_some_and(|class| RETRIED_CLASSES.contains(&class))
    {
        return Ok(Err(RetryRefused::ClassNotRetried {
            class: routing_class,
        }));
    }
    // T4 — not a hold boot rebuilt (NC-03).
    if restored {
        return Ok(Err(RetryRefused::RestoredHold));
    }
    Ok(Ok(Hold {
        reservation_id: to_arr("reservation_id", &reservation)?,
        document_id: DocumentId::from_bytes(to_arr("document_id", &document)?),
        lnd,
        doc_type,
        routing_class,
        unsigned_xml_sha256,
        previous_hash,
    }))
}

/// «Передати ще раз» (module docs). The caller holds the register's write lease; `dps` and
/// `fn_sign` are the register's own tax-service channel and key.
pub async fn retry_delivery(
    pool: &SqlitePool,
    dps: &dyn DpsChannel,
    fn_sign: &CheckSignBlob,
    fiscal_number: &str,
    actor: Option<&str>,
    clock: &dyn Clock,
) -> Result<Retried, RetryError> {
    // Step 1 — the checks.
    let checked = {
        let mut conn = pool.acquire().await?;
        check(&mut conn, fiscal_number).await?
    };
    let hold = match checked {
        Ok(hold) => hold,
        Err(refusal) => return Err(refuse(pool, fiscal_number, actor, refusal).await),
    };
    let own = hold.unsigned_xml_sha256;
    let predecessor =
        held_predecessor(pool, fiscal_number, hold.lnd, hold.previous_hash.clone()).await?;

    // Step 2 — where the tax service's chain ends: the resolver's own question and verdict.
    let probe = last_chk_probe::probe(dps, fn_sign, "").await;
    match decide(&own, &predecessor, &probe) {
        Decision::Accept { server_fiscal_no } => {
            return accept(
                pool,
                fiscal_number,
                &hold,
                server_fiscal_no,
                PROOF_LAST_CHK,
                None,
                actor,
                clock,
            )
            .await
        }
        Decision::Keep(KeepReason::Predecessor { .. } | KeepReason::NoChecksBeforeFirst) => {}
        Decision::Keep(KeepReason::Indeterminate { reason }) => {
            return Err(RetryError::Refused(RetryRefused::TaxServiceUnavailable {
                reason,
            }))
        }
        Decision::Keep(other) => {
            let refusal = RetryRefused::ChainPositionUnknown {
                shown: shown(&other),
            };
            return Err(refuse(pool, fiscal_number, actor, refusal).await);
        }
    }

    // Step 3 — the re-send, through the door, under the operator's authority.
    let verdict = stage_send::resend_held(
        pool,
        dps,
        hold.reservation_id,
        &ResendAuthority::operator(actor),
    )
    .await?;

    // Step 4 — the answer.
    match verdict {
        ResendVerdict::Accepted { server_fiscal_no } => {
            let sent = Some(wire_attempts(pool, hold.document_id).await?);
            accept(
                pool,
                fiscal_number,
                &hold,
                server_fiscal_no,
                PROOF_RESEND_ANSWER,
                sent,
                actor,
                clock,
            )
            .await
        }
        ResendVerdict::AlreadyHeld => {
            let sent = Some(wire_attempts(pool, hold.document_id).await?);
            let again = last_chk_probe::probe(dps, fn_sign, "").await;
            match decide(&own, &predecessor, &again) {
                Decision::Accept { server_fiscal_no } => {
                    accept(
                        pool,
                        fiscal_number,
                        &hold,
                        server_fiscal_no,
                        PROOF_RESEND_DUPLICATE_REFUSAL,
                        sent,
                        actor,
                        clock,
                    )
                    .await
                }
                Decision::Keep(after) => Err(RetryError::Refused(RetryRefused::CopyNotShown {
                    after: shown(&after),
                })),
            }
        }
        ResendVerdict::Refused { code, detail } => {
            Err(RetryError::Refused(RetryRefused::RefusedAgain {
                code,
                text: detail,
            }))
        }
        ResendVerdict::Unanswered { detail } => {
            Err(RetryError::Refused(RetryRefused::NoAnswer { detail }))
        }
        ResendVerdict::TooSoon { wait_secs } => {
            Err(RetryError::Refused(RetryRefused::TooSoon { wait_secs }))
        }
        ResendVerdict::NotPermitted { why } => Err(refuse(
            pool,
            fiscal_number,
            actor,
            RetryRefused::NotPermitted { why },
        )
        .await),
        // Not under the operator's authority (no cap); kept total.
        ResendVerdict::AttemptsSpent { used } => {
            let refusal = RetryRefused::NotPermitted {
                why: format!("wire attempts spent: {used}"),
            };
            Err(refuse(pool, fiscal_number, actor, refusal).await)
        }
    }
}

/// The acceptance with the tax service's own id (the resolver's completion, the operator as the
/// actor), then part 1's resume.
#[allow(clippy::too_many_arguments)]
async fn accept(
    pool: &SqlitePool,
    fiscal_number: &str,
    hold: &Hold,
    server_fiscal_no: String,
    proof: &'static str,
    sent: Option<i64>,
    actor: Option<&str>,
    clock: &dyn Clock,
) -> Result<Retried, RetryError> {
    if let Err(e) = held_resolution::accept_with_tax_service_id(
        pool,
        fiscal_number,
        hold.reservation_id,
        &server_fiscal_no,
        &hold.unsigned_xml_sha256,
        hold.lnd,
        proof,
        actor,
        RETRY_ACCEPTED_EVENT,
    )
    .await
    {
        tracing::error!(
            target: "prro::services::reconciliation::delivery_retry",
            fiscal_number,
            server_fiscal_no = %server_fiscal_no,
            error = %e,
            "the tax service accepted the held document, but the acceptance could not be stored"
        );
        return Err(RetryError::Refused(RetryRefused::NotStored {
            why: e.to_string(),
        }));
    }
    let delivery_resume = match resume_after_ruling(pool, fiscal_number, actor, clock).await {
        Ok(None) => None,
        Ok(Some(resumed)) => Some(DeliveryResumeOutcome::Resumed(resumed)),
        Err(ResumeError::Refused(refusal)) => Some(DeliveryResumeOutcome::Refused(refusal)),
        Err(ResumeError::Internal(e)) => {
            tracing::error!(
                target: "prro::services::reconciliation::delivery_retry",
                fiscal_number,
                error = %format!("{e:#}"),
                "delivery not resumed after the accepted re-send — run prro admin resume-delivery"
            );
            Some(DeliveryResumeOutcome::Failed(format!("{e:#}")))
        }
    };
    Ok(Retried {
        fiscal_number: fiscal_number.to_string(),
        reservation_id_hex: hex_lower(&hold.reservation_id),
        lnd: hold.lnd,
        doc_type: hold.doc_type.clone(),
        server_fiscal_no,
        sent,
        proof,
        delivery_resume,
    })
}

/// A refusal: its WARNING row when it has one ([`RetryRefused::recorded`]).
async fn refuse(
    pool: &SqlitePool,
    fiscal_number: &str,
    actor: Option<&str>,
    refusal: RetryRefused,
) -> RetryError {
    if refusal.recorded() {
        let payload = serde_json::json!({
            "fiscal_number": fiscal_number,
            "code": refusal.code(),
            "message": refusal.message(),
        });
        if let Err(e) = audit_log::append(
            pool,
            "node_state",
            fiscal_number,
            RETRY_REFUSED_EVENT,
            Severity::Warning,
            actor,
            Some(&payload.to_string()),
        )
        .await
        {
            return RetryError::Internal(e.into());
        }
    }
    RetryError::Refused(refusal)
}

/// The document's real wire attempts so far (the first send included).
async fn wire_attempts(pool: &SqlitePool, document_id: DocumentId) -> sqlx::Result<i64> {
    sqlx::query_scalar(
        "SELECT COUNT(*) FROM transport_trace WHERE document_id = ? AND is_probe = 0",
    )
    .bind(&document_id.as_bytes()[..])
    .fetch_one(pool)
    .await
}

/// What the tax service showed, for the refusal's sentence.
fn shown(reason: &KeepReason) -> String {
    match reason {
        KeepReason::Foreign { actual_id } => {
            format!("its latest check is {actual_id}, neither this document nor the one before it")
        }
        KeepReason::Unreadable { actual_id } => {
            format!("its latest check {actual_id} cannot be read")
        }
        KeepReason::NoFiscalId => {
            "its latest check is this document, but without a fiscal number".to_string()
        }
        KeepReason::NoChecks | KeepReason::NoChecksBeforeFirst => {
            "it has no check of this register".to_string()
        }
        KeepReason::Predecessor { actual_id } => {
            format!("its latest check is {actual_id}, the document before this one")
        }
        other => format!("{other:?}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every refusal has its own code; the preconditions are 64, the tax service's answers 65,
    /// "later" 75.
    #[test]
    fn every_refusal_has_its_code_and_exit_code() {
        let cases = vec![
            (
                RetryRefused::NotADrainHold { why: "x".into() },
                "DELIVERY_RETRY_NOT_A_DRAIN_HOLD",
                64,
            ),
            (
                RetryRefused::NodeMode {
                    mode: "BLOCKED".into(),
                },
                "DELIVERY_RETRY_NODE_MODE",
                64,
            ),
            (
                RetryRefused::ClassNotRetried { class: None },
                "DELIVERY_RETRY_CLASS_NOT_RETRIED",
                64,
            ),
            (
                RetryRefused::RestoredHold,
                "DELIVERY_RETRY_RESTORED_HOLD",
                64,
            ),
            (
                RetryRefused::ChainPositionUnknown { shown: "x".into() },
                "DELIVERY_RETRY_CHAIN_POSITION_UNKNOWN",
                65,
            ),
            (
                RetryRefused::RefusedAgain {
                    code: Some(-5),
                    text: "x".into(),
                },
                "DELIVERY_RETRY_REFUSED_AGAIN",
                65,
            ),
            (
                RetryRefused::NotPermitted { why: "x".into() },
                "DELIVERY_RETRY_NOT_PERMITTED",
                65,
            ),
            (
                RetryRefused::TaxServiceUnavailable { reason: "x".into() },
                "DELIVERY_RETRY_TAX_SERVICE_UNAVAILABLE",
                75,
            ),
            (
                RetryRefused::TooSoon { wait_secs: 1 },
                "DELIVERY_RETRY_TOO_SOON",
                75,
            ),
            (
                RetryRefused::NoAnswer { detail: "x".into() },
                "DELIVERY_RETRY_NO_ANSWER",
                75,
            ),
            (
                RetryRefused::CopyNotShown { after: "x".into() },
                "DELIVERY_RETRY_COPY_NOT_SHOWN",
                75,
            ),
            (
                RetryRefused::NotStored { why: "x".into() },
                "DELIVERY_RETRY_NOT_STORED",
                75,
            ),
        ];
        for (refusal, code, exit) in cases {
            assert_eq!(refusal.code(), code);
            assert_eq!(refusal.exit_code(), exit, "{code}");
            assert!(!refusal.message().is_empty());
        }
    }

    /// T3's list: the chain mismatch and the unreadable answers are not sent again.
    #[test]
    fn the_chain_mismatch_and_unreadable_answers_are_not_retried() {
        for class in [
            "MacRecovery",
            "ProbeRequired",
            "WrapperBug",
            "DrainChainSettleRetry",
        ] {
            assert!(!RETRIED_CLASSES.contains(&class), "{class}");
        }
        for class in [
            "TransientRetry",
            "TerminalReject",
            "FnConfigError",
            "OperatorEscalation",
        ] {
            assert!(RETRIED_CLASSES.contains(&class), "{class}");
        }
    }
}
