//! Offline codes asked for by the running service, when a register is running low.
//!
//! Until now codes came only from `prro admin request-offline-codes`, with the service
//! stopped. A register that works offline by itself (`auto_entry`) but is never given new
//! codes stops being able to once the last one is spent.
//!
//! The rule is the reference cash-register program's: when the free codes are at or below
//! a minimum, ask for a batch — but only while the register is ONLINE with an OPENED shift,
//! nothing of an offline session is still waiting to be sent, and no document is in flight.
//! Checked on the first tick after start and then periodically, which also covers "right
//! after returning from offline". OFF by default (`[offline] auto_replenish_codes`).
//!
//! ## What is delicate
//!
//! A request for codes moves the chain: the tax service re-bases its tip onto it. If the
//! answer is lost on the way, nobody here knows whether the tip moved
//! ([`ReplenishError::DpsTransport`]) — until the tax service is ASKED: the replenish service
//! asks its latest check at once, and settles the request as processed or not
//! (`offline_code_replenish::clear_ambiguity`). While that is not settled (the ambiguity is
//! OUTSTANDING, `offline_code_replenish::outstanding_ambiguity`) the automation asks for no
//! codes: its tick only tries to settle it — with the loop's own back-off, and no row for an
//! attempt that could not ask — and goes on once it is settled.
//!
//! The stop is not new state: it is read off the audit log. Before the wire an
//! [`EVENT_ATTEMPT`] row is written (the intent, like the `SENDING` marker of a document);
//! after it exactly one outcome row. The register is stopped while its latest row is the
//! attempt itself (the process died in between) or [`EVENT_FORK_SUSPECTED`] — until a LATER
//! document of the register has been accepted by the tax service: that acceptance is the proof
//! that both sides agree on the tip again. An [`EVENT_AMBIGUOUS`] row is no longer a stop (the
//! outstanding ambiguity is). This module moves no seed itself: the chain seed is moved by the
//! replenish service — its success path, and its settling of a lost answer.

use std::collections::HashMap;
use std::time::{Duration, Instant};

use sqlx::SqlitePool;

use crate::app::App;
use crate::db::models::enums::{NodeMode, Severity, ShiftState};
use crate::db::repositories::{
    audit_log, delivery_reservation, fiscal_documents, fiscal_number_config, node_state,
    offline_sessions,
};
use crate::services::offline_sync::auto_entry::DpsReachability;
use crate::services::offline_sync::offline_code_replenish::{
    self, ClearOutcome, OfflineCodeReplenishService, ReplenishError, RequestedBy,
};
use crate::services::write_path::stage_sign::SigningContext;
use crate::transports::dps::channel::DpsChannel;

/// The audit entity the rows below belong to (`entity_id` is the fiscal number).
pub const AUDIT_ENTITY: &str = "offline_code_replenish";
/// The intent: written BEFORE the request goes on the wire.
pub const EVENT_ATTEMPT: &str = "AUTO_REPLENISH_ATTEMPT";
/// Codes were received and stored.
pub const EVENT_GRANTED: &str = "AUTO_REPLENISH_GRANTED";
/// The replenish service refused before the wire (a backlog or a document in flight).
pub const EVENT_SKIPPED: &str = "AUTO_REPLENISH_SKIPPED";
/// Something on this side failed before the wire.
pub const EVENT_LOCAL_FAILURE: &str = "AUTO_REPLENISH_LOCAL_FAILURE";
/// The tax service answered with a refusal.
pub const EVENT_REFUSED: &str = "AUTO_REPLENISH_REFUSED";
/// No answer: the replenish service then asked the tax service whether it processed the
/// request. Not a stop: while that is not settled the tick only tries to settle it.
pub const EVENT_AMBIGUOUS: &str = "AUTO_REPLENISH_AMBIGUOUS";
/// The two chains are known or bound to disagree. STOPS the register.
pub const EVENT_FORK_SUSPECTED: &str = "AUTO_REPLENISH_FORK_SUSPECTED";
/// A later accepted document lifted a stop.
pub const EVENT_RESUMED: &str = "AUTO_REPLENISH_RESUMED";
/// The largest request there is would leave the pool at or below the threshold
/// ([`Why::DeadCodesFillTheRequest`]): not asked. Not a stop — the numbers are looked at again
/// every pass, and the row is written again only when they have changed.
pub const EVENT_POOL_CANNOT_BE_FILLED: &str = "OFFLINE_CODES_POOL_CANNOT_BE_FILLED";

/// The tax service's "your previous hash is not my tip".
const ERROR_BAD_HASH_PREV: i32 = -12;
/// The most codes one request may ask for (the request builder clamps to the same).
pub const BATCH_CAP: i64 = 2000;
/// The document index sent with the request — what the manual command sends, and what the
/// tax service has accepted live.
const DOCUMENT_INDEX: u32 = 1;

/// The settings, already within bounds (`OfflineCfg::auto_replenish`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Settings {
    pub enabled: bool,
    /// Ask when the free codes are at or below this — unless the register has its own
    /// `min_offline_codes`.
    pub min_free: i64,
    /// How many to ask for — unless the register has its own `max_offline_codes`.
    pub batch: i64,
    /// How often the registers are looked at.
    pub check_every: Duration,
    /// How long a register is left alone after a refusal or a failure on this side.
    pub backoff: Duration,
    /// How long the connection check before a request may take.
    pub reach_timeout: Duration,
}

/// What is known about a register when deciding.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Facts {
    /// Offline work is enabled for the register.
    pub offline_enabled: bool,
    pub mode: NodeMode,
    pub shift_state: ShiftState,
    /// Offline documents the tax service has not been sent yet.
    pub undrained: i64,
    /// A document is in flight on this chain.
    pub fence_active: bool,
    /// Codes a sale could take right now.
    pub free_codes: i64,
    /// Codes spent on documents the tax service will never be given: it returns them in every
    /// answer, inside the size asked for (`offline_sessions::codes_spent_never_delivered`).
    pub dead_codes: i64,
    /// The register's own threshold; `0` — use the general one.
    pub register_min: i64,
    /// The register's own batch; `0` — use the general one.
    pub register_max: i64,
    /// The automation is stopped for this register (see the module doc).
    pub stopped: bool,
}

/// Why no request is made.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Why {
    Disabled,
    RegisterOfflineDisabled,
    Stopped,
    NotOnline,
    ShiftNotOpened,
    UndrainedBacklog,
    DocumentInFlight,
    EnoughCodes,
    /// A batch no larger than the threshold would be asked for again on every pass.
    BatchNotAboveThreshold,
    /// So many codes are spent on documents the tax service will never be given that even a
    /// request of [`BATCH_CAP`] leaves the pool at or below the threshold: it would be asked for
    /// again on every pass ([`EVENT_POOL_CANNOT_BE_FILLED`]).
    DeadCodesFillTheRequest,
    /// An earlier request's lost answer is not settled yet and could not be settled now
    /// (`offline_code_replenish::outstanding_ambiguity`); the register rests for the back-off.
    PendingClear,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Decision {
    Request { size: u32 },
    No(Why),
}

/// At or below how many free codes a register asks: its own `min_offline_codes`, or the
/// general setting when it has none.
pub fn threshold(settings: &Settings, register_min: i64) -> i64 {
    if register_min > 0 {
        register_min
    } else {
        settings.min_free
    }
}

/// Ask for codes now? `size` is the stock of usable codes wanted; the replenish service adds the
/// dead ones to it.
pub fn decide(settings: &Settings, facts: &Facts) -> Decision {
    if !settings.enabled {
        return Decision::No(Why::Disabled);
    }
    if !facts.offline_enabled {
        return Decision::No(Why::RegisterOfflineDisabled);
    }
    if facts.stopped {
        return Decision::No(Why::Stopped);
    }
    // ONLINE exactly: while a register is on its way back the drain is still moving the
    // tip, and in every other mode it either cannot or must not talk to the tax service.
    if facts.mode != NodeMode::Online {
        return Decision::No(Why::NotOnline);
    }
    // OPENED exactly: the pending-drain states have a backlog, OPENING / CLOSING may have a
    // shift document whose fate is unknown, and the rest are not an open shift.
    if facts.shift_state != ShiftState::Opened {
        return Decision::No(Why::ShiftNotOpened);
    }
    if facts.undrained > 0 {
        return Decision::No(Why::UndrainedBacklog);
    }
    if facts.fence_active {
        return Decision::No(Why::DocumentInFlight);
    }
    let threshold = threshold(settings, facts.register_min);
    if facts.free_codes > threshold {
        return Decision::No(Why::EnoughCodes);
    }
    let batch = if facts.register_max > 0 {
        facts.register_max
    } else {
        settings.batch
    }
    .min(BATCH_CAP);
    if batch <= threshold {
        return Decision::No(Why::BatchNotAboveThreshold);
    }
    if BATCH_CAP - facts.dead_codes <= threshold {
        return Decision::No(Why::DeadCodesFillTheRequest);
    }
    Decision::Request { size: batch as u32 }
}

/// May the tick try to settle an outstanding ambiguity now? `Some(why)` when not: the feature or
/// the register's offline work is off, the automation is stopped, the register is not ONLINE
/// exactly, or what refuses a request before the wire refuses this too (an undelivered offline
/// backlog, a document in flight). The shift and the free codes do not matter: a seed left
/// behind the tax service's tip hurts the next document whatever the pool holds.
pub fn may_clear(settings: &Settings, facts: &Facts) -> Option<Why> {
    if !settings.enabled {
        return Some(Why::Disabled);
    }
    if !facts.offline_enabled {
        return Some(Why::RegisterOfflineDisabled);
    }
    if facts.stopped {
        return Some(Why::Stopped);
    }
    if facts.mode != NodeMode::Online {
        return Some(Why::NotOnline);
    }
    if facts.undrained > 0 {
        return Some(Why::UndrainedBacklog);
    }
    if facts.fence_active {
        return Some(Why::DocumentInFlight);
    }
    None
}

/// What a failed request means for the automation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Failure {
    /// Refused before the wire because of the register's state; nothing to note.
    Skipped,
    /// Failed on this side before the wire.
    Local,
    /// The tax service said no.
    Refused,
    /// The answer was lost — the register rests for the back-off; an ambiguity the replenish
    /// service could not settle at once is settled before anything else is asked.
    Ambiguous,
    /// The chains disagree, or are bound to — the register is stopped.
    ForkSuspected,
}

/// Sort a failure. No catch-all arm: a new kind of error has to be sorted here before the
/// code compiles.
pub fn classify(error: &ReplenishError) -> Failure {
    match error {
        ReplenishError::UndrainedOfflineBacklog { .. }
        | ReplenishError::FenceActive { .. }
        | ReplenishError::PendingClear { .. } => Failure::Skipped,
        ReplenishError::T112Build(_)
        | ReplenishError::Sign(_)
        | ReplenishError::IntentNotRecorded(_)
        | ReplenishError::NodeStateMissing
        | ReplenishError::Db(_) => Failure::Local,
        // "Your previous hash is not my tip": the request was not processed, but the two
        // chains already disagree.
        ReplenishError::DpsServer { code, .. } if *code == ERROR_BAD_HASH_PREV => {
            Failure::ForkSuspected
        }
        ReplenishError::DpsServer { .. } => Failure::Refused,
        // A lost answer — settled at once as processed (the seed moved, no codes) or not.
        ReplenishError::DpsTransport(_) | ReplenishError::AnswerLostConfirmedLate { .. } => {
            Failure::Ambiguous
        }
        // Both come from the persist step AFTER the tax service answered: its tip moved,
        // ours did not.
        ReplenishError::SeedUpdateMissing | ReplenishError::Internal(_) => Failure::ForkSuspected,
    }
}

/// When the registers are looked at next.
#[derive(Debug, Clone, Copy)]
pub struct Schedule {
    next: Instant,
}

impl Schedule {
    /// Due at once: the first look is on the first tick after start.
    pub fn starting(now: Instant) -> Self {
        Self { next: now }
    }

    pub fn is_due(&self, now: Instant) -> bool {
        now >= self.next
    }

    pub fn passed(&mut self, now: Instant, every: Duration) {
        self.next = now + every;
    }
}

/// What the loop remembers between passes (lost at a restart, which only means one more
/// request to a tax service that has already said no once).
#[derive(Debug, Default)]
pub struct Memory {
    not_before: HashMap<String, Instant>,
}

impl Memory {
    fn resting(&self, fiscal_number: &str, now: Instant) -> bool {
        self.not_before
            .get(fiscal_number)
            .is_some_and(|until| now < *until)
    }

    fn rest(&mut self, fiscal_number: &str, until: Instant) {
        self.not_before.insert(fiscal_number.to_string(), until);
    }
}

/// What one look at one register came to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    /// No request was made.
    NotAsked(Why),
    /// The register is resting after a refusal or a failure.
    Resting,
    /// The tax service could not be reached; nothing was sent.
    Unreachable,
    /// The register could not be read, or the intent could not be recorded; nothing was
    /// sent.
    NotReady,
    Granted {
        inserted: u64,
    },
    Failed(Failure),
}

/// The newest document of the register the tax service has accepted — the witness that
/// lifts a stop when it moves.
async fn accepted_lnd(pool: &SqlitePool, fiscal_number: &str) -> sqlx::Result<Option<i64>> {
    offline_code_replenish::newest_accepted_lnd(pool, fiscal_number).await
}

/// Codes a sale could take: unused AND issued by the tax service — the very condition the
/// write path consumes a code under.
async fn free_codes(pool: &SqlitePool, fiscal_number: &str) -> sqlx::Result<i64> {
    sqlx::query_scalar(
        "SELECT COUNT(*) FROM offline_codes \
         WHERE fiscal_number = ? AND consumed_at IS NULL AND dps_code IS NOT NULL",
    )
    .bind(fiscal_number)
    .fetch_one(pool)
    .await
}

/// The latest row of the automation for a register: its event and its payload (`null` when it has
/// none that can be read).
async fn latest_row(
    pool: &SqlitePool,
    fiscal_number: &str,
) -> sqlx::Result<Option<(String, serde_json::Value)>> {
    // ordering-justified: `audit_id` is `audit_log`'s INTEGER PRIMARY KEY AUTOINCREMENT -
    // unique and strictly increasing in insertion order, so "the latest row" has exactly
    // one winner and it is the row written last.
    let row: Option<(String, Option<String>)> = sqlx::query_as(
        "SELECT event_type, event_payload_json FROM audit_log \
         WHERE entity_type = ? AND entity_id = ? \
         ORDER BY audit_id DESC LIMIT 1",
    )
    .bind(AUDIT_ENTITY)
    .bind(fiscal_number)
    .fetch_optional(pool)
    .await?;
    Ok(row.map(|(event, payload)| {
        let payload = payload
            .and_then(|text| serde_json::from_str(&text).ok())
            .unwrap_or_default();
        (event, payload)
    }))
}

/// The accepted-document number recorded in a row of the automation.
fn recorded_lnd(payload: &serde_json::Value) -> Option<i64> {
    payload.get("accepted_lnd").and_then(|v| v.as_i64())
}

/// The register's latest row stops the automation. A lost answer ([`EVENT_AMBIGUOUS`]) does not:
/// the outstanding ambiguity it may leave is settled by asking, not waited out.
fn is_stop(event: &str) -> bool {
    event == EVENT_ATTEMPT || event == EVENT_FORK_SUSPECTED
}

/// Is the automation stopped for this register? Read-only; also what the status reports.
///
/// Stopped while the latest row is a stop AND no document newer than the one recorded in
/// it has been accepted since.
pub async fn is_stopped(pool: &SqlitePool, fiscal_number: &str) -> sqlx::Result<bool> {
    let Some((event, payload)) = latest_row(pool, fiscal_number).await? else {
        return Ok(false);
    };
    if !is_stop(&event) {
        return Ok(false);
    }
    Ok(accepted_lnd(pool, fiscal_number).await? <= recorded_lnd(&payload))
}

async fn note(
    pool: &SqlitePool,
    fiscal_number: &str,
    event: &str,
    severity: Severity,
    payload: serde_json::Value,
) -> sqlx::Result<i64> {
    audit_log::append(
        pool,
        AUDIT_ENTITY,
        fiscal_number,
        event,
        severity,
        None,
        Some(&payload.to_string()),
    )
    .await
}

/// Look at one register and, if it is running low and may ask, ask.
///
/// Never returns an error: a register that cannot be read is skipped this pass, and what
/// happened is in the audit log.
#[allow(clippy::too_many_arguments)]
pub async fn tick_for_register(
    app: &App,
    dps: &dyn DpsChannel,
    sign_ctx: &SigningContext,
    reachability: Option<&dyn DpsReachability>,
    settings: &Settings,
    fiscal_number: &str,
    memory: &mut Memory,
    now: Instant,
) -> Outcome {
    if memory.resting(fiscal_number, now) {
        return Outcome::Resting;
    }
    let pool = app.db();
    let Ok(Some(register)) = fiscal_number_config::get(pool, fiscal_number).await else {
        return Outcome::NotReady;
    };
    let Ok(Some(node)) = node_state::get(pool, fiscal_number).await else {
        return Outcome::NotReady;
    };
    let (Ok(undrained), Ok(fence_active), Ok(free), Ok(dead_codes), Ok(accepted), Ok(latest)) = (
        fiscal_documents::count_undrained_diverging_offline_docs(pool, fiscal_number).await,
        delivery_reservation::fn_fence_active_pool(pool, fiscal_number).await,
        free_codes(pool, fiscal_number).await,
        offline_sessions::codes_spent_never_delivered(pool, fiscal_number).await,
        accepted_lnd(pool, fiscal_number).await,
        latest_row(pool, fiscal_number).await,
    ) else {
        return Outcome::NotReady;
    };

    // A stop, and whether a later accepted document has lifted it.
    let mut stopped = false;
    if let Some((event, payload)) = &latest {
        if is_stop(event) {
            if accepted > recorded_lnd(payload) {
                let lifted = note(
                    pool,
                    fiscal_number,
                    EVENT_RESUMED,
                    Severity::Info,
                    serde_json::json!({ "after": event, "accepted_lnd": accepted }),
                )
                .await;
                // The stop stays until its lifting is on record.
                stopped = lifted.is_err();
            } else {
                stopped = true;
            }
        }
    }

    let facts = Facts {
        offline_enabled: register.offline_enabled,
        mode: node.mode,
        shift_state: node.shift_state,
        undrained,
        fence_active,
        free_codes: free,
        dead_codes,
        register_min: register.min_offline_codes,
        register_max: register.max_offline_codes,
        stopped,
    };

    // An earlier request's lost answer, not settled yet: this tick only tries to settle it
    // (`clear_ambiguity`: under the lease, the question outside any transaction). Settled → the
    // automation goes on in this same tick; not settled → the register rests for the back-off,
    // and no row is written for an attempt that could not ask.
    let Ok(pending) = offline_code_replenish::outstanding_ambiguity(pool, fiscal_number).await
    else {
        return Outcome::NotReady;
    };
    if pending.is_some() {
        if let Some(why) = may_clear(settings, &facts) {
            return Outcome::NotAsked(why);
        }
        match offline_code_replenish::clear_ambiguity(
            app,
            dps,
            sign_ctx,
            fiscal_number,
            RequestedBy::Service,
        )
        .await
        {
            Ok(
                None
                | Some(
                    ClearOutcome::Processed { .. }
                    | ClearOutcome::NotProcessed
                    | ClearOutcome::AlreadyThere,
                ),
            ) => {}
            Ok(Some(ClearOutcome::StillOutstanding(_))) | Err(_) => {
                memory.rest(fiscal_number, now + settings.backoff);
                return Outcome::NotAsked(Why::PendingClear);
            }
        }
    }

    let size = match decide(settings, &facts) {
        Decision::Request { size } => size,
        Decision::No(why) => {
            if why == Why::DeadCodesFillTheRequest {
                // One row while the numbers stand: nothing of the automation is written between two
                // passes that both end here, so an unchanged state has this very row as the latest.
                // Never over a stop: a stopped register is answered `Stopped`.
                let numbers = serde_json::json!({
                    "dead_codes": dead_codes,
                    "cap": BATCH_CAP,
                    "threshold": threshold(settings, register.min_offline_codes),
                });
                let on_record = latest.is_some_and(|(event, payload)| {
                    event == EVENT_POOL_CANNOT_BE_FILLED && payload == numbers
                });
                if !on_record {
                    let _ = note(
                        pool,
                        fiscal_number,
                        EVENT_POOL_CANNOT_BE_FILLED,
                        Severity::Warning,
                        numbers,
                    )
                    .await;
                }
            }
            return Outcome::NotAsked(why);
        }
    };

    // A service that is plainly not there is not asked: a refused connection must not
    // become an "outcome unknown".
    if let Some(probe) = reachability {
        if !probe.reachable(settings.reach_timeout).await {
            return Outcome::Unreachable;
        }
    }

    // The intent, before the wire. Without it on record nothing is sent.
    let intent = note(
        pool,
        fiscal_number,
        EVENT_ATTEMPT,
        Severity::Info,
        serde_json::json!({ "accepted_lnd": accepted, "size": size, "free": free }),
    )
    .await;
    if intent.is_err() {
        return Outcome::NotReady;
    }

    let result = OfflineCodeReplenishService::replenish_signed_by(
        app,
        dps,
        sign_ctx,
        fiscal_number,
        register.header_tn(),
        DOCUMENT_INDEX,
        size,
        RequestedBy::Service,
    )
    .await;

    match result {
        Ok(summary) => {
            let free_now = free_codes(pool, fiscal_number).await.unwrap_or(free);
            let _ = note(
                pool,
                fiscal_number,
                EVENT_GRANTED,
                Severity::Info,
                serde_json::json!({
                    "received": summary.codes_received,
                    "inserted": summary.inserted,
                    "deduped": summary.deduped,
                    "free": free_now,
                }),
            )
            .await;
            // Granted and still short (the service gave fewer than asked, or the same ones
            // again): asking again at once would only move the chain for nothing.
            if free_now <= threshold(settings, register.min_offline_codes) {
                memory.rest(fiscal_number, now + settings.backoff);
            }
            Outcome::Granted {
                inserted: summary.inserted,
            }
        }
        Err(error) => {
            let failure = classify(&error);
            let (event, severity) = match failure {
                Failure::Skipped => (EVENT_SKIPPED, Severity::Info),
                Failure::Local => (EVENT_LOCAL_FAILURE, Severity::Warning),
                Failure::Refused => (EVENT_REFUSED, Severity::Warning),
                // Settled at once as processed: the chain is confirmed, only the codes are late.
                Failure::Ambiguous
                    if matches!(error, ReplenishError::AnswerLostConfirmedLate { .. }) =>
                {
                    (EVENT_AMBIGUOUS, Severity::Warning)
                }
                Failure::Ambiguous => (EVENT_AMBIGUOUS, Severity::Critical),
                Failure::ForkSuspected => (EVENT_FORK_SUSPECTED, Severity::Critical),
            };
            let _ = note(
                pool,
                fiscal_number,
                event,
                severity,
                serde_json::json!({ "accepted_lnd": accepted, "error": error.to_string() }),
            )
            .await;
            match failure {
                // Ambiguous: the link just lost an answer; whatever is still to settle is settled
                // first when the register is looked at again.
                Failure::Local | Failure::Refused | Failure::Ambiguous => {
                    memory.rest(fiscal_number, now + settings.backoff)
                }
                // Skipped: the state that refused it is looked at again next pass.
                // ForkSuspected: the row just written is the stop.
                Failure::Skipped | Failure::ForkSuspected => {}
            }
            Outcome::Failed(failure)
        }
    }
}
