//! What a person watching a register needs to see at a glance — read-only.
//!
//! `GET /v1/status/:fn` already says the register's mode and shift. This adds the numbers
//! behind "is it all right": how many offline documents the tax service has not confirmed
//! yet, how many documents wait for a person, how many offline codes are left, how much of
//! the monthly offline limit is used — and [`attention`], the list of reasons the register
//! needs somebody, empty when it does not. A monitoring script (or the kit's status
//! command) needs nothing else to raise a flag.
//!
//! Nothing here writes, takes a lease or talks to the network.

use sqlx::SqlitePool;

use crate::db::models::enums::{NodeMode, ShiftState};
use crate::db::repositories::fiscal_documents::{RULED_OUT_SQL, UNDECIDED_SQL};
use crate::db::repositories::{fiscal_number_config, offline_sessions};
use crate::services::time_budget::{
    self, Clock, OFFLINE_MONTH_MAX_SECONDS, SHIFT_DURATION_NEAR_SECONDS,
};

/// The register's counters.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Counters {
    /// Documents issued offline that the tax service has not confirmed yet.
    pub offline_backlog: i64,
    /// Documents held for manual reconciliation that nobody ruled on yet
    /// (`fiscal_documents::is_undecided`) — each waits for a person.
    pub manual_reconciliation: i64,
    /// Documents a person ruled "not accepted" (`fiscal_documents::is_ruled_out`): settled, they
    /// ask for nothing and raise no [`attention`].
    pub ruled_out: i64,
    /// Offline codes a document can still take (`offline_sessions::usable_codes`).
    pub offline_codes_free: i64,
    /// Seconds of offline work this calendar month.
    pub offline_month_seconds_used: i64,
    /// Offline work is enabled for the register.
    pub offline_enabled: bool,
    /// The automatic request for offline codes is stopped for the register: its last
    /// request broke off half-way or the chains disagree, and no later document has been
    /// accepted since (`offline_sync::auto_replenish`). A lost answer is not a stop — it is
    /// [`codes_request_pending_check`] until the tax service is asked.
    pub auto_replenish_stopped: bool,
    /// Seconds since the register's current shift was opened — the 24 h shift budget
    /// (`time_budget::Budgets::shift_seconds`); `None` when there is no shift to measure.
    pub shift_seconds: Option<i64>,
}

/// Read the counters of `fiscal_number`.
pub async fn counters(
    pool: &SqlitePool,
    clock: &dyn Clock,
    fiscal_number: &str,
) -> sqlx::Result<Counters> {
    // Issued offline (it has an offline number), not confirmed, not given up on.
    let offline_backlog: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM fiscal_documents \
         WHERE fiscal_number = ? AND offline_fiscal_no IS NOT NULL \
           AND state IN ('OFFLINE_LOCAL_ACK','SENDING','SENT','KVT1','KVT2','ERROR_RETRYABLE')",
    )
    .bind(fiscal_number)
    .fetch_one(pool)
    .await?;
    let (manual_reconciliation, ruled_out): (i64, i64) = sqlx::query_as(&format!(
        "SELECT COUNT(CASE WHEN {UNDECIDED_SQL} THEN 1 END), \
                COUNT(CASE WHEN {RULED_OUT_SQL} THEN 1 END) \
         FROM fiscal_documents \
         WHERE fiscal_number = ? AND state = 'REQUIRES_MANUAL_RECONCILIATION'",
    ))
    .bind(fiscal_number)
    .fetch_one(pool)
    .await?;
    let offline_codes_free = offline_sessions::usable_codes(pool, fiscal_number).await?;
    let budgets = time_budget::compute_budgets_for_fn(pool, clock, fiscal_number).await?;
    let offline_month_seconds_used = budgets.month_seconds.unwrap_or(0);
    let shift_seconds = budgets.shift_seconds;
    let offline_enabled = fiscal_number_config::get(pool, fiscal_number)
        .await?
        .is_some_and(|register| register.offline_enabled);
    let auto_replenish_stopped =
        crate::services::offline_sync::auto_replenish::is_stopped(pool, fiscal_number).await?;
    Ok(Counters {
        offline_backlog,
        manual_reconciliation,
        ruled_out,
        offline_codes_free,
        offline_month_seconds_used,
        offline_enabled,
        auto_replenish_stopped,
        shift_seconds,
    })
}

/// The register's DETACHED shifts (design "a new shift during a long outage"): shifts closed
/// offline whose Z the tax service has not received yet, after which the next shift was opened —
/// rows in `CLOSING_LOCAL_PENDING_DRAIN`, or in `REQUIRES_MANUAL_RECONCILIATION` after a stop,
/// that are not the register's current shift (`shifts::detached_for_fn`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct DetachedShifts {
    /// How many.
    pub total: i64,
    /// How many of them are in manual reconciliation.
    pub in_manual_reconciliation: i64,
}

/// Read the detached shifts of `fiscal_number`.
pub async fn detached_shifts(
    pool: &SqlitePool,
    fiscal_number: &str,
) -> sqlx::Result<DetachedShifts> {
    let rows = crate::db::repositories::shifts::detached_for_fn(pool, fiscal_number).await?;
    let count = |n: usize| i64::try_from(n).unwrap_or(i64::MAX);
    Ok(DetachedShifts {
        total: count(rows.len()),
        in_manual_reconciliation: count(
            rows.iter()
                .filter(|r| r.state == ShiftState::RequiresManualReconciliation)
                .count(),
        ),
    })
}

/// Why the register needs a person — stable codes, in a fixed order; empty when it does not.
///
/// Working offline is NOT a reason: the register sells and returns by itself. A reason is
/// something that will not resolve without somebody.
pub fn attention(
    mode: NodeMode,
    shift_state: ShiftState,
    has_signing_key: bool,
    key_expiring: bool,
    counters: &Counters,
) -> Vec<&'static str> {
    attention_with_detached(
        mode,
        shift_state,
        has_signing_key,
        key_expiring,
        counters,
        DetachedShifts::default(),
    )
}

/// [`attention`] for a register that may hold detached shifts: a detached shift in manual
/// reconciliation needs a person exactly as the current shift in that state does, and raises
/// the same code, `SHIFT_REQUIRES_MANUAL_RECONCILIATION` (once). With no detached shift in
/// manual reconciliation the answer is [`attention`]'s.
pub fn attention_with_detached(
    mode: NodeMode,
    shift_state: ShiftState,
    has_signing_key: bool,
    key_expiring: bool,
    counters: &Counters,
    detached: DetachedShifts,
) -> Vec<&'static str> {
    attention_with_held(
        mode,
        shift_state,
        has_signing_key,
        key_expiring,
        counters,
        detached,
        false,
    )
}

/// Whether a document of the register is held for its delivery while the register sells offline
/// (bd `PRRO_GATE-e69` step 3 — a drain hold resting under an interrupted drain,
/// `offline_sync::drain_interrupt`'s one predicate). Reads only.
pub async fn delivery_held_selling_offline(
    pool: &SqlitePool,
    fiscal_number: &str,
) -> sqlx::Result<bool> {
    crate::services::offline_sync::drain_interrupt::hold_rests_offline_now(pool, fiscal_number)
        .await
}

/// Whether an earlier request for offline codes lost its answer and the tax service has not yet
/// been asked whether it processed it (`offline_code_replenish::outstanding_ambiguity` — the one
/// reader): the next request, or the service's automatic tick, asks first. Reads only.
pub async fn codes_request_pending_check(
    pool: &SqlitePool,
    fiscal_number: &str,
) -> sqlx::Result<bool> {
    Ok(
        crate::services::offline_sync::offline_code_replenish::outstanding_ambiguity(
            pool,
            fiscal_number,
        )
        .await?
        .is_some(),
    )
}

/// The reason of a register whose current header lacks a requisite its receipts and reports must
/// carry ([`header_incomplete`]). `GET /v1/status/:fn` puts it last: the register works and its
/// documents print, without the line that is empty.
pub const HEADER_INCOMPLETE: &str = "HEADER_INCOMPLETE";

/// Whether the register's CURRENT header lacks a requisite — the same predicate that refuses such
/// a header when a register is added or its header is changed
/// ([`super::register_header::HeaderValues::empty_fields`]). Documents already issued print under
/// the header they were issued under, whatever this says. Never a refusal here.
pub fn header_incomplete(register: &fiscal_number_config::FnConfig) -> bool {
    !super::register_header::HeaderValues::from(register)
        .empty_fields()
        .is_empty()
}

/// [`attention_with_held`] for a register that may have a request for offline codes waiting
/// for its check ([`codes_request_pending_check`]): `CODES_REQUEST_PENDING_CHECK`, last. With
/// nothing waiting the answer is [`attention_with_held`]'s.
#[allow(clippy::too_many_arguments)]
pub fn attention_with_codes_check(
    mode: NodeMode,
    shift_state: ShiftState,
    has_signing_key: bool,
    key_expiring: bool,
    counters: &Counters,
    detached: DetachedShifts,
    held_selling_offline: bool,
    codes_request_pending_check: bool,
) -> Vec<&'static str> {
    let mut reasons = attention_with_held(
        mode,
        shift_state,
        has_signing_key,
        key_expiring,
        counters,
        detached,
        held_selling_offline,
    );
    if codes_request_pending_check {
        reasons.push("CODES_REQUEST_PENDING_CHECK");
    }
    reasons
}

/// Whether a document of the register has waited for the tax service's late answer long enough for a
/// person to be shown it (`fiscal_documents::waiting_answer_behind`, the one read). In every mode:
/// the register that stopped asking (offline) still has the document. Reads only.
pub async fn tax_answer_behind(pool: &SqlitePool, fiscal_number: &str) -> sqlx::Result<bool> {
    Ok(
        crate::db::repositories::fiscal_documents::waiting_answer_behind(pool, fiscal_number)
            .await?
            .iter()
            .any(|d| d.is_shown()),
    )
}

/// [`attention_with_codes_check`] for a register that may have a document waiting for the tax
/// service's late answer ([`tax_answer_behind`]): `TAX_ANSWER_BEHIND`, last. The register sells;
/// its Z report waits for the document. With nothing waiting the answer is
/// [`attention_with_codes_check`]'s.
#[allow(clippy::too_many_arguments)]
pub fn attention_with_answer_behind(
    mode: NodeMode,
    shift_state: ShiftState,
    has_signing_key: bool,
    key_expiring: bool,
    counters: &Counters,
    detached: DetachedShifts,
    held_selling_offline: bool,
    codes_request_pending_check: bool,
    tax_answer_behind: bool,
) -> Vec<&'static str> {
    let mut reasons = attention_with_codes_check(
        mode,
        shift_state,
        has_signing_key,
        key_expiring,
        counters,
        detached,
        held_selling_offline,
        codes_request_pending_check,
    );
    if tax_answer_behind {
        reasons.push("TAX_ANSWER_BEHIND");
    }
    reasons
}

/// Whether a document of the register rests in manual reconciliation because the tax service did
/// not confirm it (`fiscal_documents::probe_escalated_documents`, the one read). In every mode; also
/// while it cannot be asked about again. Reads only.
pub async fn document_not_confirmed(pool: &SqlitePool, fiscal_number: &str) -> sqlx::Result<bool> {
    Ok(
        !crate::db::repositories::fiscal_documents::probe_escalated_documents(pool, fiscal_number)
            .await?
            .is_empty(),
    )
}

/// [`attention_with_answer_behind`] for a register that may have a document the tax service did not
/// confirm ([`document_not_confirmed`]): `DOCUMENT_NOT_CONFIRMED`, last. Nothing asks about it by
/// itself: the operator's `recheck-document` does. With no such document the answer is
/// [`attention_with_answer_behind`]'s.
#[allow(clippy::too_many_arguments)]
pub fn attention_with_document_not_confirmed(
    mode: NodeMode,
    shift_state: ShiftState,
    has_signing_key: bool,
    key_expiring: bool,
    counters: &Counters,
    detached: DetachedShifts,
    held_selling_offline: bool,
    codes_request_pending_check: bool,
    tax_answer_behind: bool,
    document_not_confirmed: bool,
) -> Vec<&'static str> {
    let mut reasons = attention_with_answer_behind(
        mode,
        shift_state,
        has_signing_key,
        key_expiring,
        counters,
        detached,
        held_selling_offline,
        codes_request_pending_check,
        tax_answer_behind,
    );
    if document_not_confirmed {
        reasons.push("DOCUMENT_NOT_CONFIRMED");
    }
    reasons
}

/// Whether the register is stopped only until the tax service answers about a held document
/// (`stopped_register::waits_for_the_tax_service` — the question the refusal code asks too). Reads
/// only.
pub async fn waits_tax_service(pool: &SqlitePool, fiscal_number: &str) -> sqlx::Result<bool> {
    let mut conn = pool.acquire().await?;
    super::stopped_register::waits_for_the_tax_service(&mut conn, fiscal_number).await
}

/// `attention` of a register that may be stopped only until the tax service answers
/// ([`waits_tax_service`]): `WAITS_TAX_SERVICE`, first, in place of `NODE_STOP_MODE` — the gateway
/// settles the stop by itself and no person is needed for it. Otherwise `attention` as it is.
pub fn attention_naming_the_stop(
    attention: Vec<&'static str>,
    waits_tax_service: bool,
) -> Vec<&'static str> {
    let mut reasons = Vec::with_capacity(attention.len() + 1);
    if waits_tax_service {
        reasons.push("WAITS_TAX_SERVICE");
    }
    reasons.extend(
        attention
            .into_iter()
            .filter(|reason| !(waits_tax_service && *reason == "NODE_STOP_MODE")),
    );
    reasons
}

/// `attention` of a register the tax service said it does not hold, not confirmed yet
/// (`registration_check::suspicion_stands`): `REGISTRATION_NOT_CONFIRMED`, first, in every mode and
/// beside the mode's own reason. Otherwise `attention` as it is.
pub fn attention_naming_the_suspicion(
    attention: Vec<&'static str>,
    suspicion_stands: bool,
) -> Vec<&'static str> {
    let mut reasons = Vec::with_capacity(attention.len() + 1);
    if suspicion_stands {
        reasons.push("REGISTRATION_NOT_CONFIRMED");
    }
    reasons.extend(attention);
    reasons
}

/// The refused, or never signed, END of the offline session being delivered, nothing standing in its
/// place (`session_end::refused_end`, the one read): the register cannot get back to `ONLINE` until
/// another END is taken. In every mode, with a shift or without one. Reads only.
pub(crate) async fn offline_session_end_refused(
    pool: &SqlitePool,
    fiscal_number: &str,
) -> sqlx::Result<Option<super::offline_sync::session_end::RefusedEnd>> {
    let mut conn = pool.acquire().await?;
    super::offline_sync::session_end::refused_end(&mut conn, fiscal_number).await
}

/// `attention` of a register whose offline session's END is dead ([`offline_session_end_refused`]),
/// last: `OFFLINE_SESSION_END_NOT_SIGNED` when the cashier's key did not sign it,
/// `OFFLINE_SESSION_END_REFUSED` when the tax service refused it. The drain makes another END by
/// itself, but the cause (the key; `-14`: the key is not registered) is usually a person's to remove.
/// Otherwise `attention` as it is.
pub(crate) fn attention_naming_the_refused_end(
    attention: Vec<&'static str>,
    end_refused: Option<&super::offline_sync::session_end::RefusedEnd>,
) -> Vec<&'static str> {
    let mut reasons = attention;
    match end_refused {
        Some(dead) if dead.end.never_signed() => reasons.push("OFFLINE_SESSION_END_NOT_SIGNED"),
        Some(_) => reasons.push("OFFLINE_SESSION_END_REFUSED"),
        None => {}
    }
    reasons
}

/// `attention` for a register whose listener speaks HTTPS with a certificate near its end or past it
/// (`certificate_ends`, `runtime::ingress::tls::About::ends_soon`): the calling programs stop trusting
/// it on that day. It is still served.
pub fn attention_naming_the_certificate(
    attention: Vec<&'static str>,
    certificate_ends: bool,
) -> Vec<&'static str> {
    let mut reasons = attention;
    if certificate_ends {
        reasons.push("TLS_CERTIFICATE_EXPIRES");
    }
    reasons
}

/// The offline session being delivered cannot be closed: the drain's last step was refused
/// (`backlog_drain::record_finalize_refused`, one row per session and reason), and the drain is
/// refused again on every tick until somebody removes the cause. Of the register's session that is
/// `DRAINING` now: closed, or sold in again after an interruption, it is nobody's trouble. Derived,
/// never stored. The status and the maintenance page ask this one. Reads only.
pub(crate) async fn offline_session_finalize_refused(
    pool: &SqlitePool,
    fiscal_number: &str,
) -> sqlx::Result<bool> {
    sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM offline_sessions s \
           JOIN audit_log a ON a.entity_type = 'node_state' AND a.entity_id = s.fiscal_number \
            AND a.event_type = ?2 \
            AND json_extract(a.event_payload_json, '$.session_id') \
                = lower(hex(s.offline_session_id)) \
          WHERE s.fiscal_number = ?1 AND s.state = 'DRAINING')",
    )
    .bind(fiscal_number)
    .bind(super::offline_sync::backlog_drain::FINALIZE_REFUSED_EVENT)
    .fetch_one(pool)
    .await
}

/// `attention` of a register whose offline session cannot be closed
/// ([`offline_session_finalize_refused`]): `OFFLINE_SESSION_FINALIZE_REFUSED`, last. Otherwise
/// `attention` as it is.
pub fn attention_naming_the_refused_finalize(
    attention: Vec<&'static str>,
    finalize_refused: bool,
) -> Vec<&'static str> {
    let mut reasons = attention;
    if finalize_refused {
        reasons.push("OFFLINE_SESSION_FINALIZE_REFUSED");
    }
    reasons
}

/// [`attention_with_detached`] for a register that may sell offline with a document held for
/// its delivery (`held_selling_offline`, [`delivery_held_selling_offline`]): the register sells,
/// but the held document waits for the tax service, and if it does not heal by itself it needs
/// a person — `DELIVERY_HELD_SELLING_OFFLINE`, beside `NODE_STOP_MODE`'s place (a register is
/// one or the other). With nothing held the answer is [`attention_with_detached`]'s.
pub fn attention_with_held(
    mode: NodeMode,
    shift_state: ShiftState,
    has_signing_key: bool,
    key_expiring: bool,
    counters: &Counters,
    detached: DetachedShifts,
    held_selling_offline: bool,
) -> Vec<&'static str> {
    let mut reasons = Vec::new();
    match mode {
        NodeMode::StopMode => reasons.push("NODE_STOP_MODE"),
        NodeMode::Blocked => reasons.push("NODE_BLOCKED"),
        NodeMode::CryptoDegraded => reasons.push("NODE_CRYPTO_DEGRADED"),
        NodeMode::Deregistered => reasons.push("REGISTER_DEREGISTERED"),
        NodeMode::Online | NodeMode::GoingOffline | NodeMode::Offline | NodeMode::GoingOnline => {}
    }
    if held_selling_offline {
        reasons.push("DELIVERY_HELD_SELLING_OFFLINE");
    }
    if shift_state == ShiftState::RequiresManualReconciliation
        || detached.in_manual_reconciliation > 0
    {
        reasons.push("SHIFT_REQUIRES_MANUAL_RECONCILIATION");
    }
    if shift_state == ShiftState::Error {
        reasons.push("SHIFT_ERROR");
    }
    // The shift a sale can still be issued in has run 23 h or more: at 24 h every document but
    // the close is refused (`SHIFT_DURATION_LIMIT_EXCEEDED`) and the automatic Z closes the
    // shift. A warning only —
    // nothing is refused by it; it stays while the shift stays open.
    if matches!(
        shift_state,
        ShiftState::Opened | ShiftState::OpenedLocalPendingDrain
    ) && counters
        .shift_seconds
        .is_some_and(|s| s >= SHIFT_DURATION_NEAR_SECONDS)
    {
        reasons.push("SHIFT_DURATION_LIMIT_NEAR");
    }
    if counters.manual_reconciliation > 0 {
        reasons.push("DOCUMENTS_REQUIRE_MANUAL_RECONCILIATION");
    }
    if !has_signing_key {
        reasons.push("NO_SIGNING_KEY");
    }
    if key_expiring {
        reasons.push("KEY_EXPIRING");
    }
    if counters.offline_enabled && counters.offline_codes_free == 0 {
        reasons.push("NO_OFFLINE_CODES");
    }
    if counters.offline_month_seconds_used >= OFFLINE_MONTH_MAX_SECONDS {
        reasons.push("OFFLINE_MONTH_LIMIT_REACHED");
    }
    if counters.auto_replenish_stopped {
        reasons.push("AUTO_REPLENISH_STOPPED");
    }
    reasons
}
