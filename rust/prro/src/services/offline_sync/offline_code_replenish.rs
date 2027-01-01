//! PR-C4 — `OfflineCodeReplenishService`: manual-trigger T=112 replenish.
//!
//! ## Flow (order is load-bearing per architect ruling)
//!
//! 1. **Acquire** the per-FN single-writer lease via `App::acquire_fn_gate` —
//!    the SAME gate the write-path holds during every `fiscalize` call.
//!    Replenish advances the chain seed and MUST serialise against concurrent
//!    SELLs (a seed race = chain fork).
//! 2. Read `node_state.last_known_unsigned_xml_sha256` → `mac_hex` (empty
//!    string if None / genesis).
//! 3. Build the T=112 request XML via `t112::build_t112_request` — for the usable codes wanted
//!    PLUS those spent on documents the tax service will never be given (its answer tops up the
//!    whole unused stock, they included), at most [`BATCH_CAP`]. The one place of that sum.
//! 4. **Sign** the XML bytes (ATTACHED CAdES-BES) via `SigningContext` — the
//!    same provider seam the write-path's `stage_sign` uses; injected in the
//!    service constructor, NOT constructed inline.
//!    Then the INTENT, committed in a short transaction of its own before the call: the
//!    `OFFLINE_CODES_REQUEST_INTENT` row with the request's hash and the seed it was built on. Not
//!    written → not sent. A process that dies inside the call leaves the intent without an outcome,
//!    and the next start — or the next request, whichever comes first — makes it the ambiguity of
//!    step 7 ([`a_dead_request_is_a_lost_answer`]). So does the next document when the process
//!    lives on but could not record the outcome: the register is marked in memory.
//! 5. **Outside any DB transaction**: call `channel.ask_offline_codes`.
//! 6. On DPS success, in **ONE `with_immediate` envelope**:
//!    `insert_dps_codes_tx` + `update_last_known_xml_sha_tx` to sha256 of the
//!    request XML bytes.
//!    (C-i live proof 2026-07-07: DPS chain tip econtent == our request XML
//!    verbatim; sha256 confirmed against the cabinet.)
//! 7. What a failed call proves is the classification of a document's send
//!    (`DpsError::code_request_failure`). Refused, or never left (the connection could not be
//!    opened): one Warning row, NO persist, NO seed advance, nothing to settle, typed error
//!    surfaced. Anything else — no answer, or one that does not tell — is
//!    ambiguous: NO retry of the request, no codes. The
//!    `OFFLINE_CODES_REQUEST_AMBIGUOUS` row records the request's hash and the seed it was
//!    built on, and the SAME call asks the tax service's latest check (`lastChk`) once —
//!    [`clear_ambiguity`]'s rule: the request itself → the seed advances to its hash
//!    (witness `T112_CONFIRMED_LATE`, no codes); the seed it was built on → nothing moved, but
//!    only from a question asked [`NOT_PROCESSED_MIN_GAP_SECS`] or more after the loss (earlier
//!    the request may still be in progress there, and the old tip writes nothing); anything else,
//!    or no answer → the ambiguity stays OUTSTANDING ([`outstanding_ambiguity`]).
//! 8. While an ambiguity is outstanding, every later request settles it FIRST (step 2c, before
//!    the new request is built on a seed that may be stale) and is refused
//!    (`CODES_REQUEST_PENDING_CLEAR`, nothing signed, nothing sent) if it cannot. The start
//!    settles it too, with the answer its tip guard (and the recheck of a block) already asked
//!    for ([`settle_with_latest_check`]), before that answer is judged.
//! 9. So does the next ONLINE document, BEFORE it is signed on a seed that may be stale
//!    ([`settle_before_document`], called by the write path under the lease it holds, before
//!    anything of the document exists). Only for a register MARKED in memory
//!    ([`UnsettledCodesMarks`]: set where step 7 leaves the ambiguity outstanding and by the start,
//!    [`mark_from_the_ledger`]; cleared when it is settled or the ledger holds none), so an
//!    ordinary receipt reads nothing for it. It never refuses the document and writes nothing of its
//!    own: whatever the question shows, the document goes on. In particular INSIDE the gap: the
//!    old tip settles nothing, and the document goes out on the seed it has — accepted if the tax
//!    service never took the request, `-12` if it finishes processing it in between, exactly as
//!    before this step. An OFFLINE document does not ask.
//! 10. While offline documents chained past the request are undelivered none of the above settles it
//!     (the seed has moved, the backlog refuses): the DRAIN does, before it sends the first of them —
//!     the request is the tax service's tip → the tail is re-chained onto it and the ambiguity
//!     settled in one transaction (`backlog_drain`, `rechain`); the tip cannot be read → nothing is
//!     sent, the register goes back to selling offline and the next due drain asks again. A start in
//!     between leaves such a register to the drain: its tip guard does not block a tip that is this
//!     very request, and the recheck lifts a block put on it before
//!     (`boot_phase::TipConsistency::OwnOutstandingRequest`).
//!
//! A seed that already IS the request's hash when the clear reads it (an operator's reseed to the tip
//! the tax service named) settles the ambiguity without a question
//! ([`ClearOutcome::AlreadyThere`]).
//!
//! ## Invariant preservation
//!
//! - **#1** (no wire/crypto inside tx): gate acquired, MAC read, XML built,
//!   sign called, DPS called — all BEFORE `with_immediate`; only the persist
//!   + seed advance land inside the envelope.
//! - **#2** (single-writer per FN): `acquire_fn_gate` serialises against the
//!   write-path and the online-convergence tick for the same FN.
//! - **#4** (idempotency): `insert_dps_codes_tx` uses `INSERT OR IGNORE`
//!   against the partial unique index; duplicates are silently deduped.
//!   No-retry on transport error is intentional (non-idempotent DPS-side).
//! - **#5 / INV-11** (SIZE bounds): enforced by `t112::build_t112_request`
//!   (0 → error; >2000 → clamped to 2000 per WebCheck cap).
//! - **#8** (seed advance via existing primitive only): uses the same
//!   `node_state::update_last_known_xml_sha_tx` that `stage_send` and
//!   `stage_offline_ack` use; no new state-machine transitions.

use std::sync::Arc;

use sha2::{Digest, Sha256};
use sqlx::SqlitePool;

use crate::app::App;
use crate::crypto::errors::CryptoError;
use crate::crypto::provider::SignCmsRequest;
use crate::db::models::enums::{NodeMode, Severity};
use crate::db::repositories::{
    audit_log, chain_seed_transitions, delivery_reservation, node_state, offline_sessions,
};
use crate::db::tx::with_immediate;
use crate::runtime::fn_gate::UnsettledCodesMarks;
use crate::services::offline_sync::auto_replenish::BATCH_CAP;
use crate::services::reconciliation::tax_answer::{self, Asked, Raw, Reading, Subject};
use crate::services::reconciliation::tax_answer_rows::{read_and_record, About};
use crate::services::write_path::stage_sign::SigningContext;
use crate::transports::dps::channel::DpsChannel;
use crate::transports::dps::dto::{CheckEnvelope, CheckSignBlob, DpsCheckType};
use crate::transports::dps::error::CodeRequestFailure;
use crate::transports::dps::t112;
use crate::transports::dps::t112::T112Error;

// ── Public types ────────────────────────────────────────────────────────────

/// The intent: a code request about to leave (Info, bd `PRRO_GATE-ch3j`), written and committed
/// BEFORE the wire call — what `SENDING` is for a document. Its payload is everything needed to
/// recognise the request later: `request_sha256`, `built_on` (`null` = genesis), `accepted_lnd`
/// (the same three an [`EVENT_CODES_REQUEST_AMBIGUOUS`] row records) and `asked_by` (`automatic` /
/// `manual`). Beside them, for a person, here and in the request's own outcome row: `wanted` (the
/// usable codes the caller asked for), `dead_codes`
/// (`offline_sessions::codes_spent_never_delivered`) and `asked` (the size sent). Every outcome row
/// names the same `request_sha256`; an intent without one is a request whose process died, and
/// [`a_dead_request_is_a_lost_answer`] is the only reader of it.
pub const EVENT_CODES_REQUEST_INTENT: &str = "OFFLINE_CODES_REQUEST_INTENT";
/// Audit event written when the tax service accepted a code request and the codes were stored.
/// Written on the `node_state` entity of the register, in the SAME transaction that stores the
/// codes, advances the chain seed and writes the `chain_seed_transitions` witness — so the row
/// exists exactly when the codes do. Payload carries counts only, never a code.
pub const EVENT_CODES_RECEIVED: &str = "OFFLINE_CODES_RECEIVED";
/// The tax service answered the code request with a refusal: nothing stored, seed unchanged.
pub const EVENT_CODES_REQUEST_REFUSED: &str = "OFFLINE_CODES_REQUEST_REFUSED";
/// The connection to the tax service could not be opened: the request was not sent, nothing stored,
/// seed unchanged, nothing to settle. The outcome of its intent, like the refusal above.
pub const EVENT_CODES_REQUEST_NOT_SENT: &str = "OFFLINE_CODES_REQUEST_NOT_SENT";
/// No answer after the request was sent, or one that does not tell (`-3`, `-4`, an answer that does
/// not decode): whether the tax service processed it is unknown.
/// Its payload records `request_sha256` (what the tax service's tip is if it processed the
/// request), `built_on_seed` (what it is if it did not; `null` = genesis) and `accepted_lnd`
/// (the newest accepted document then) — what [`outstanding_ambiguity`] reads.
pub const EVENT_CODES_REQUEST_AMBIGUOUS: &str = "OFFLINE_CODES_REQUEST_AMBIGUOUS";
/// An ambiguous request settled by asking the tax service ([`clear_ambiguity`]), Info:
/// `outcome: "processed"` (the seed advanced to the request's hash in the same transaction, with
/// its `T112_CONFIRMED_LATE` witness; no codes), `outcome: "not_processed"` (nothing moved) or
/// `outcome: "already_there"` (the seed already was the request's hash: nothing asked, nothing
/// moved).
pub const EVENT_CODES_REQUEST_CLEARED: &str = "OFFLINE_CODES_REQUEST_CLEARED";
/// The refusal code of a request made while an earlier one's lost answer is not settled yet
/// ([`ReplenishError::PendingClear`]).
pub const CODES_REQUEST_PENDING_CLEAR: &str = "CODES_REQUEST_PENDING_CLEAR";

/// What a clear records as its `trigger`: right after the answer was lost, in the same call.
const TRIGGER_ANSWER_LOST: &str = "answer_lost";
/// … at the start of a later request, before it is built.
const TRIGGER_BEFORE_REQUEST: &str = "before_request";
/// … by the service's automatic tick (`auto_replenish`), on its own.
const TRIGGER_SERVICE_TICK: &str = "service_tick";
/// … by the start's tip guard, with the answer to its own `lastChk` (`boot_phase`).
pub const TRIGGER_BOOT_TIP_GUARD: &str = "boot_tip_guard";
/// … by the recheck of a tip-guard block (the start's, or the operator's), with the answer to its
/// own `lastChk` (`tip_block`).
pub const TRIGGER_TIP_RECHECK: &str = "tip_recheck";
/// … by the write path, before an online document is signed ([`settle_before_document`]).
const TRIGGER_BEFORE_DOCUMENT: &str = "before_document";
/// … by the drain, before its first undelivered document goes on the wire: the undelivered tail is
/// re-chained onto the request in the same transaction (`rechain`).
pub(crate) const TRIGGER_BEFORE_DRAIN: &str = "before_drain";
/// … by the held resolver, in the transaction that takes out a receipt the tax service refused
/// because it stands on the request (`reconciliation::held_resolution`).
pub(crate) const TRIGGER_HELD_DOCUMENT: &str = "held_document";

/// How [`clear_locked`] learns the tax service's latest check.
enum Question<'a> {
    /// Ask it now: `lastChk`, signed with a fresh `rro_fn_sign` of the register's key.
    Ask {
        dps: &'a dyn DpsChannel,
        sign_ctx: &'a SigningContext,
    },
    /// Ask it now with the `rro_fn_sign` the caller has built for this very request (the write
    /// path: the one its document's own `lastChk` confirmation uses).
    AskSigned {
        dps: &'a dyn DpsChannel,
        fn_sign: &'a CheckSignBlob,
    },
    /// Already asked by the caller: its answer.
    Answered(&'a Raw),
}

/// Record a code request the tax service did not accept, on the register's `node_state`
/// entity. A plain append: these paths store nothing, so there is no transaction to join.
/// A failed append is logged and does NOT change the returned error — callers (the automatic
/// request's stop logic) classify on that error, and a refusal must not turn into a local
/// failure because its evidence row could not be written. Returns whether the row is on record.
async fn record_unaccepted(
    pool: &sqlx::SqlitePool,
    fiscal_number: &str,
    event_type: &str,
    severity: Severity,
    payload: serde_json::Value,
) -> bool {
    let recorded = audit_log::append(
        pool,
        "node_state",
        fiscal_number,
        event_type,
        severity,
        None,
        Some(&payload.to_string()),
    )
    .await;
    if let Err(error) = &recorded {
        tracing::warn!(
            fiscal_number,
            event_type,
            %error,
            "could not record {event_type} for register {fiscal_number}"
        );
    }
    recorded.is_ok()
}

/// Who asked for the codes; recorded as `requested_by` in [`EVENT_CODES_RECEIVED`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RequestedBy {
    /// `prro admin request-offline-codes` (via [`OfflineCodeReplenishService::replenish`]).
    Operator,
    /// The running service's automatic request (`auto_replenish`).
    Service,
}

impl RequestedBy {
    pub fn as_str(self) -> &'static str {
        match self {
            RequestedBy::Operator => "operator",
            RequestedBy::Service => "service",
        }
    }

    /// `asked_by` of the intent row ([`EVENT_CODES_REQUEST_INTENT`]).
    fn asked_by(self) -> &'static str {
        match self {
            RequestedBy::Operator => "manual",
            RequestedBy::Service => "automatic",
        }
    }
}

/// Outcome of a successful [`OfflineCodeReplenishService::replenish`] call.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReplenishSummary {
    /// Number of codes returned by DPS in this call.
    pub codes_received: usize,
    /// Number of codes actually written to `offline_codes` (new rows).
    pub inserted: u64,
    /// Number of codes silently skipped because `(fiscal_number, dps_code)`
    /// already existed (partial UNIQUE `ux_offline_codes_fn_dps_code`).
    pub deduped: u64,
    /// Lowercase hex of `sha256(request_xml_bytes)` — the new chain seed
    /// stored in `node_state.last_known_unsigned_xml_sha256`.
    pub new_seed_hex: String,
    /// The exact T=112 request XML that was signed and sent to DPS. Exposed
    /// so callers/tests can verify the chain-seed advance equals
    /// `sha256(request_xml)` (the C-i invariant) and audit the wire payload.
    /// Contains no secrets — FN/TN are public fiscal identifiers.
    pub request_xml: String,
}

/// Typed error from [`OfflineCodeReplenishService::replenish`].
#[derive(Debug)]
pub enum ReplenishError {
    /// T=112 request builder rejected the inputs (SIZE == 0 is the only
    /// current trigger; SIZE > 2000 is silently clamped by the builder).
    T112Build(T112Error),
    /// CAdES-BES signing of the XML bytes failed.
    Sign(CryptoError),
    /// The request's intent ([`EVENT_CODES_REQUEST_INTENT`]) could not be recorded, so the request
    /// was NOT sent: nothing left, nothing changed.
    IntentNotRecorded(anyhow::Error),
    /// The connection to the tax service could not be opened, so the request was NOT sent: nothing
    /// left, nothing changed, nothing to settle.
    NotSent(String),
    /// DPS definitely refused the request (by its status code).  NO codes were
    /// persisted; seed UNCHANGED.
    DpsServer { code: i32, message: String },
    /// Ambiguous: the request left and no answer came (timeout, connection reset, etc.), or the
    /// answer does not tell whether it was taken. NO codes persisted; seed UNCHANGED; NO retry
    /// (T=112 is non-idempotent server-side — see module docs).
    DpsTransport(String),
    /// bd `PRRO_GATE-knk` — an undrained offline backlog rests, so OUR chain tip is a value DPS
    /// has never accepted and the T=112 is GUARANTEED to earn `-12 ERROR_BAD_HASH_PREV`. Refused
    /// BEFORE the wire call: nothing signed, nothing sent, seed unchanged, node NOT pushed into
    /// `STOP_MODE`. The remedy is to drain, and the message says so.
    UndrainedOfflineBacklog {
        fiscal_number: String,
        undrained: i64,
    },
    /// bd `PRRO_GATE-2fr` — the S7-2 delivery fence is up, refused BEFORE the wire.
    ///
    /// The fence check inside the persist envelope stays (it is the fail-closed authority and the
    /// TOCTOU backstop); this one exists because refusing after the wire is not the same thing.
    /// DPS processes whatever it is asked and re-bases its chain onto that request, so a
    /// post-wire refusal leaves THEIR tip advanced and OURS untouched — a fork the operator only
    /// meets when the next document earns `-12`.
    FenceActive { fiscal_number: String },
    /// The tax service no longer holds the register (`services::deregistered`): refused BEFORE the
    /// request is built.
    RegisterDeregistered { fiscal_number: String },
    /// The tax service's "not registered" stands (`registration_check::suspicion_stands`): refused
    /// BEFORE the request is built, whoever asks — it takes the request as a link of the chain.
    RegistrationNotConfirmed { fiscal_number: String },
    /// An earlier code request's answer was lost and whether the tax service processed it is not
    /// settled yet (its latest check could not be asked, or does not tell — `reason`): a new
    /// request would be built on a seed that may be stale, so it is refused BEFORE it is built —
    /// nothing signed, nothing sent, nothing written. The next request (or the service's
    /// automatic tick) asks the tax service again. [`CODES_REQUEST_PENDING_CLEAR`].
    PendingClear {
        fiscal_number: String,
        reason: String,
    },
    /// The answer was lost, and the tax service's latest check, asked at once, showed it HAD
    /// processed the request: the chain seed advanced to the request's hash with its witness, as
    /// a granted answer would have moved it — but no codes arrived (the next request brings them:
    /// the tax service returns its whole unused stock).
    AnswerLostConfirmedLate { error: String, new_seed_hex: String },
    /// `node_state` row missing for the FN — structural breach (App boot
    /// must upsert the row before replenish is called).
    NodeStateMissing,
    /// `update_last_known_xml_sha_tx` returned false (row disappeared
    /// between the read and the persist — should not happen under the gate).
    SeedUpdateMissing,
    /// SQLite error from a repository call.
    Db(sqlx::Error),
    /// Any other non-recoverable internal error (e.g., `with_immediate`
    /// envelope failure).
    Internal(anyhow::Error),
}

impl std::fmt::Display for ReplenishError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ReplenishError::T112Build(e) => write!(f, "T=112 build error: {e}"),
            ReplenishError::Sign(e) => write!(f, "CMS sign error: {e}"),
            ReplenishError::IntentNotRecorded(e) => write!(
                f,
                "the code request could not be recorded before sending ({e}), so it was NOT sent: \
                 nothing changed"
            ),
            ReplenishError::NotSent(error) => write!(
                f,
                "the connection to the tax service could not be opened ({error}), so the code \
                 request was NOT sent: nothing changed"
            ),
            ReplenishError::DpsServer { code, message } => {
                write!(f, "DPS server error {code}: {message}")
            }
            ReplenishError::DpsTransport(msg) => write!(f, "DPS transport error: {msg}"),
            ReplenishError::UndrainedOfflineBacklog {
                fiscal_number,
                undrained,
            } => write!(
                f,
                "replenish refused: FN {fiscal_number} has {undrained} undrained offline \
                 document(s), so the local chain tip is ahead of the one DPS holds — the T=112 \
                 would earn -12 ERROR_BAD_HASH_PREV and put the node into STOP_MODE. DRAIN THE \
                 BACKLOG FIRST (bring the node online and let the drain complete), then request \
                 codes again."
            ),
            ReplenishError::FenceActive { fiscal_number } => write!(
                f,
                "replenish refused: FN {fiscal_number} has an active delivery reservation (S7-2 \
                 fence) — a document is in flight on this chain and its outcome is not yet \
                 applied. Nothing was sent to DPS. RESOLVE THE IN-FLIGHT DELIVERY FIRST (let it \
                 settle, or complete the held reservation), then request codes again."
            ),
            ReplenishError::RegisterDeregistered { fiscal_number } => write!(
                f,
                "replenish refused: FN {fiscal_number}: {}. Nothing was sent.",
                crate::services::deregistered::REFUSAL
            ),
            ReplenishError::RegistrationNotConfirmed { fiscal_number } => write!(
                f,
                "{}: replenish refused: FN {fiscal_number}: the tax service says the register is \
                 not registered, and that is not confirmed yet. Nothing was sent.",
                crate::services::deregistered::REGISTRATION_NOT_CONFIRMED
            ),
            ReplenishError::PendingClear {
                fiscal_number,
                reason,
            } => write!(
                f,
                "{CODES_REQUEST_PENDING_CLEAR}: FN {fiscal_number} — the answer to an earlier code \
                 request was lost and the tax service has not yet confirmed whether it processed \
                 that request ({reason}). This request was NOT sent: nothing was signed or sent. \
                 The service asks the tax service again before the next request; request codes \
                 again later."
            ),
            ReplenishError::AnswerLostConfirmedLate {
                error,
                new_seed_hex,
            } => write!(
                f,
                "the answer to the code request was lost ({error}), and the tax service's latest \
                 check shows it processed the request: the chain seed is confirmed ({new_seed_hex}) \
                 but no codes arrived — request codes again to receive them."
            ),
            ReplenishError::NodeStateMissing => write!(f, "node_state row missing for FN"),
            ReplenishError::SeedUpdateMissing => {
                write!(
                    f,
                    "seed update returned false (node_state row missing during persist)"
                )
            }
            ReplenishError::Db(e) => write!(f, "DB error: {e}"),
            ReplenishError::Internal(e) => write!(f, "internal error: {e}"),
        }
    }
}

impl std::error::Error for ReplenishError {}

// ── A lost answer, and how it is settled ────────────────────────────────────

/// An earlier code request whose answer was lost and whose fate is not settled yet
/// ([`outstanding_ambiguity`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Ambiguity {
    /// `sha256(request_xml)` — the tax service's chain tip if it processed the request (a code
    /// request is a link of its chain), and the value a granted answer would have made the seed.
    pub request_sha256: [u8; 32],
    /// The chain seed the request was built on (its `<MAC>`; `None` = genesis) — the tax
    /// service's tip if it did NOT process it.
    pub built_on: Option<[u8; 32]>,
    /// The newest document of the register the tax service had accepted when the request was
    /// made (`None`: none).
    pub accepted_lnd: Option<i64>,
    /// Seconds since the loss was recorded — the `created_at` of the
    /// `OFFLINE_CODES_REQUEST_AMBIGUOUS` row, written right after the wire call came back empty,
    /// by the database's clock, judged by it as the held resolver judges its resend gap. `0` for
    /// the loss of the call that is asking.
    pub age_secs: i64,
}

/// The least time after a lost code request before the tax service's latest check may prove it
/// was NOT processed: absence of the request right after a timeout proves nothing — the tax
/// service may still be processing it. The SAME gap the held resolver waits before it resends a
/// held document (`held_resolution::HELD_RESEND_MIN_GAP_SECS`: the longest per-call deadline plus a
/// minute), not a second number. "Processed" needs no wait: the request itself as the tax
/// service's tip proves it.
pub const NOT_PROCESSED_MIN_GAP_SECS: i64 =
    crate::services::reconciliation::held_resolution::HELD_RESEND_MIN_GAP_SECS;

/// What asking the tax service settled ([`clear_ambiguity`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ClearOutcome {
    /// It processed the request: the seed advanced to the request's hash, with its witness and
    /// an Info `OFFLINE_CODES_REQUEST_CLEARED` row, in one transaction. No codes are stored.
    Processed { new_seed: [u8; 32] },
    /// It did not: the Info row only, nothing else moves.
    NotProcessed,
    /// The chain seed already IS the request's hash (it got there another way, e.g. an operator's
    /// reseed to the tip the tax service named): the Info row only, nothing asked, nothing moves.
    AlreadyThere,
    /// Not settled, and nothing was written: the reason.
    StillOutstanding(String),
}

impl ClearOutcome {
    /// Settled: its `OFFLINE_CODES_REQUEST_CLEARED` row is written and nothing is outstanding.
    fn is_settled(&self) -> bool {
        !matches!(self, ClearOutcome::StillOutstanding(_))
    }
}

fn hex_of(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn hash_from_hex(text: &str) -> Option<[u8; 32]> {
    if text.len() != 64 {
        return None;
    }
    let mut out = [0u8; 32];
    for (i, byte) in out.iter_mut().enumerate() {
        *byte = u8::from_str_radix(text.get(i * 2..i * 2 + 2)?, 16).ok()?;
    }
    Some(out)
}

/// The ambiguity an `OFFLINE_CODES_REQUEST_AMBIGUOUS` payload records — `None` for a row written
/// before the request's hash was recorded (nothing to settle it by).
fn ambiguity_of(payload: &str, age_secs: i64) -> Option<Ambiguity> {
    let value: serde_json::Value = serde_json::from_str(payload).ok()?;
    let request_sha256 = hash_from_hex(value.get("request_sha256")?.as_str()?)?;
    let built_on = match value.get("built_on_seed")? {
        serde_json::Value::Null => None,
        other => Some(hash_from_hex(other.as_str()?)?),
    };
    let accepted_lnd = match value.get("accepted_lnd") {
        None | Some(serde_json::Value::Null) => None,
        Some(other) => Some(other.as_i64()?),
    };
    Some(Ambiguity {
        request_sha256,
        built_on,
        accepted_lnd,
        age_secs,
    })
}

/// The newest document of the register the tax service has accepted (`SENT` … `ACK`): its `lnd`.
/// The automatic request's stop witness reads the same (`auto_replenish`).
pub async fn newest_accepted_lnd<'e, E>(pool: E, fiscal_number: &str) -> sqlx::Result<Option<i64>>
where
    E: sqlx::Executor<'e, Database = sqlx::Sqlite>,
{
    sqlx::query_scalar(
        "SELECT MAX(lnd) FROM fiscal_documents \
         WHERE fiscal_number = ? AND state IN ('SENT','KVT1','KVT2','ACK')",
    )
    .bind(fiscal_number)
    .fetch_one(pool)
    .await
}

/// The register's OUTSTANDING ambiguity — the one reader every consumer uses (the request's own
/// step 2c, the automatic tick, the status). Read-only.
///
/// Outstanding = its newest `OFFLINE_CODES_REQUEST_AMBIGUOUS` row records the request's hash, and
/// after that row there is
/// - no `OFFLINE_CODES_REQUEST_CLEARED` row for the same request hash,
/// - no `OFFLINE_CODES_RECEIVED` row (a granted request: written in the same transaction as its
///   seed witness, so "a later granted witness", ordered by `audit_id` with the ambiguity),
/// - and no document accepted by the tax service newer than the one accepted when the request was
///   made (the automatic request's own stop witness): a document accepted after it chained on
///   what the tax service held, so the two chains met again whatever became of the request.
///
/// A row written before the hash was recorded is not outstanding: there is nothing to settle it by.
pub async fn outstanding_ambiguity(
    pool: &SqlitePool,
    fiscal_number: &str,
) -> sqlx::Result<Option<Ambiguity>> {
    let mut conn = pool.acquire().await?;
    outstanding_ambiguity_on(&mut conn, fiscal_number).await
}

/// [`outstanding_ambiguity`] on the caller's own connection
/// (`services::reconciliation::tax_answer`).
pub async fn outstanding_ambiguity_on(
    conn: &mut sqlx::SqliteConnection,
    fiscal_number: &str,
) -> sqlx::Result<Option<Ambiguity>> {
    // ordering-justified: `audit_id` is `audit_log`'s INTEGER PRIMARY KEY AUTOINCREMENT — unique
    // and strictly increasing in insertion order, so "the newest row" has exactly one winner.
    // The age is the database clock's, the form the held resolver judges its resend gap by
    // (`transport_trace::newest_send_tx`).
    let newest: Option<(i64, Option<String>, i64)> = sqlx::query_as(
        "SELECT audit_id, event_payload_json, \
                CAST((julianday('now') - julianday(created_at)) * 86400 AS INTEGER) \
         FROM audit_log \
         WHERE entity_type = 'node_state' AND entity_id = ? AND event_type = ? \
         ORDER BY audit_id DESC LIMIT 1",
    )
    .bind(fiscal_number)
    .bind(EVENT_CODES_REQUEST_AMBIGUOUS)
    .fetch_optional(&mut *conn)
    .await?;
    let Some((audit_id, payload, age_secs)) = newest else {
        return Ok(None);
    };
    let Some(ambiguity) = payload.as_deref().and_then(|p| ambiguity_of(p, age_secs)) else {
        return Ok(None);
    };
    let settled: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM audit_log \
           WHERE entity_type = 'node_state' AND entity_id = ? AND audit_id > ? \
             AND (event_type = ? \
                  OR (event_type = ? \
                      AND json_extract(event_payload_json, '$.request_sha256') = ?)))",
    )
    .bind(fiscal_number)
    .bind(audit_id)
    .bind(EVENT_CODES_RECEIVED)
    .bind(EVENT_CODES_REQUEST_CLEARED)
    .bind(hex_of(&ambiguity.request_sha256))
    .fetch_one(&mut *conn)
    .await?;
    if settled {
        return Ok(None);
    }
    if newest_accepted_lnd(conn, fiscal_number).await? > ambiguity.accepted_lnd {
        return Ok(None);
    }
    Ok(Some(ambiguity))
}

/// The code request of the register with THIS content whose answer was lost, settled since or not:
/// its newest `OFFLINE_CODES_REQUEST_AMBIGUOUS` row. Whether it still waits is
/// [`outstanding_ambiguity`]'s to say. Read-only (`services::reconciliation::tax_answer`).
pub async fn lost_request_on(
    conn: &mut sqlx::SqliteConnection,
    fiscal_number: &str,
    request_sha256: &[u8; 32],
) -> sqlx::Result<Option<Ambiguity>> {
    // ordering-justified: `audit_id` is `audit_log`'s INTEGER PRIMARY KEY AUTOINCREMENT, as in
    // [`outstanding_ambiguity_on`].
    let newest: Option<(String, i64)> = sqlx::query_as(
        "SELECT event_payload_json, \
                CAST((julianday('now') - julianday(created_at)) * 86400 AS INTEGER) \
         FROM audit_log \
         WHERE entity_type = 'node_state' AND entity_id = ? AND event_type = ? \
           AND json_extract(event_payload_json, '$.request_sha256') = ? \
         ORDER BY audit_id DESC LIMIT 1",
    )
    .bind(fiscal_number)
    .bind(EVENT_CODES_REQUEST_AMBIGUOUS)
    .bind(hex_of(request_sha256))
    .fetch_optional(conn)
    .await?;
    Ok(newest.and_then(|(payload, age_secs)| ambiguity_of(&payload, age_secs)))
}

/// A code request whose process died inside the call is the same thing as one whose answer was lost
/// (bd `PRRO_GATE-ch3j`): every intent of the register with no later outcome row of the SAME request
/// (`request_sha256`; another request's outcome says nothing about it) gets the
/// [`EVENT_CODES_REQUEST_AMBIGUOUS`] row the dead process did not live to write — the intent's own
/// fields and `"cause": "process_died"`. From there [`outstanding_ambiguity`] and everything that
/// settles it apply as they are; nothing is asked, sent or moved here. That row is itself an outcome
/// of the intent, so it is written once.
///
/// The CALLER holds the register's write lease: a live request holds it from before its intent to
/// after its outcome, so an intent without an outcome read here is a dead one (and one process works
/// on a database at a time, `runtime::singleton`). The caller also brings the register's mark in
/// line afterwards ([`mark_from_the_ledger`]).
///
/// The row is younger than the real loss, which can only delay the conclusion "not processed"
/// ([`NOT_PROCESSED_MIN_GAP_SECS`]), never hasten it.
pub(crate) async fn a_dead_request_is_a_lost_answer(
    pool: &SqlitePool,
    fiscal_number: &str,
) -> sqlx::Result<()> {
    // ordering-justified: `audit_id` is `audit_log`'s INTEGER PRIMARY KEY AUTOINCREMENT — unique
    // and strictly increasing in insertion order, so an outcome is read after its own intent. One
    // pass over the register's request rows (the journal is never pruned).
    let rows: Vec<(String, Option<String>)> = sqlx::query_as(
        "SELECT event_type, event_payload_json FROM audit_log \
         WHERE entity_type = 'node_state' AND entity_id = ? AND event_type IN (?, ?, ?, ?, ?, ?) \
         ORDER BY audit_id",
    )
    .bind(fiscal_number)
    .bind(EVENT_CODES_REQUEST_INTENT)
    .bind(EVENT_CODES_RECEIVED)
    .bind(EVENT_CODES_REQUEST_NOT_SENT)
    .bind(EVENT_CODES_REQUEST_REFUSED)
    .bind(EVENT_CODES_REQUEST_AMBIGUOUS)
    .bind(EVENT_CODES_REQUEST_CLEARED)
    .fetch_all(pool)
    .await?;
    let mut without_outcome: Vec<serde_json::Value> = Vec::new();
    for (event, payload) in rows {
        let row: serde_json::Value = payload
            .and_then(|p| serde_json::from_str(&p).ok())
            .unwrap_or_default();
        if event == EVENT_CODES_REQUEST_INTENT {
            without_outcome.push(row);
        } else {
            without_outcome.retain(|intent| intent["request_sha256"] != row["request_sha256"]);
        }
    }
    for intent in without_outcome {
        let row = serde_json::json!({
            "fiscal_number": fiscal_number,
            "cause": "process_died",
            "reason": "the request was sent and no outcome of it is on record (the process ended \
                       inside it, or could not write): whether the tax service processed it (and \
                       moved its chain tip) is unknown",
            "asked_by": intent["asked_by"],
            "request_sha256": intent["request_sha256"],
            "built_on_seed": intent["built_on"],
            "accepted_lnd": intent["accepted_lnd"],
        });
        audit_log::append(
            pool,
            "node_state",
            fiscal_number,
            EVENT_CODES_REQUEST_AMBIGUOUS,
            Severity::Critical,
            None,
            Some(&row.to_string()),
        )
        .await?;
    }
    Ok(())
}

/// The refusals a code request meets before the wire, applied to a clear as well: an undelivered
/// offline backlog (bd `PRRO_GATE-knk`) and a document in flight (the S7-2 fence, bd
/// `PRRO_GATE-2fr`). Read-only, under the caller's lease, outside any transaction.
async fn refuse_before_the_wire(
    pool: &SqlitePool,
    fiscal_number: &str,
) -> Result<(), ReplenishError> {
    let undrained =
        crate::db::repositories::fiscal_documents::count_undrained_diverging_offline_docs(
            pool,
            fiscal_number,
        )
        .await
        .map_err(ReplenishError::Db)?;
    if undrained > 0 {
        return Err(ReplenishError::UndrainedOfflineBacklog {
            fiscal_number: fiscal_number.to_string(),
            undrained,
        });
    }
    if delivery_reservation::fn_fence_active_pool(pool, fiscal_number)
        .await
        .map_err(ReplenishError::Db)?
    {
        return Err(ReplenishError::FenceActive {
            fiscal_number: fiscal_number.to_string(),
        });
    }
    Ok(())
}

/// The journal row ([`EVENT_CODES_REQUEST_CLEARED`]) of a settled ambiguity.
pub(crate) fn cleared_row(
    fiscal_number: &str,
    ambiguity: &Ambiguity,
    outcome: &str,
    last_chk_id: Option<&str>,
    trigger: &'static str,
    requested_by: RequestedBy,
) -> serde_json::Value {
    serde_json::json!({
        "fiscal_number": fiscal_number,
        "outcome": outcome,
        "request_sha256": hex_of(&ambiguity.request_sha256),
        "built_on_seed": ambiguity.built_on.as_ref().map(|s| hex_of(s)),
        "dps_last_chk_id": last_chk_id,
        "trigger": trigger,
        "requested_by": requested_by.as_str(),
    })
}

/// What a request confirmed late leaves in the ledger beside the seed, inside the caller's write
/// transaction: the `chain_seed_transitions` witness of `request_sha256` at `lnd_at_write` (source
/// `T112_CONFIRMED_LATE`) and the Info row `outcome: "processed"` (`row`, from [`cleared_row`]).
///
/// `lnd_at_write` is the ordinal of the first document AFTER the request in the chain: the one the
/// next document takes ([`clear_locked`]), or the first undelivered offline document's when the
/// tail is re-chained onto the request (`rechain::rechain_tail`). At equal ordinals the document is
/// the newer element for every reader (`fiscal_documents::active_chain_tip_unsigned_xml_sha256`).
pub(crate) async fn record_confirmed_late_tx(
    tx: &mut crate::db::tx::WriteTxConn<'_>,
    fiscal_number: &str,
    lnd_at_write: i64,
    request_sha256: &[u8; 32],
    mut row: serde_json::Value,
) -> anyhow::Result<()> {
    chain_seed_transitions::insert_seed_transition_tx(
        tx,
        fiscal_number,
        lnd_at_write,
        request_sha256,
        chain_seed_transitions::SOURCE_T112_CONFIRMED_LATE,
    )
    .await?;
    row["lnd_at_write"] = serde_json::json!(lnd_at_write);
    row["seed_source"] = serde_json::json!(chain_seed_transitions::SOURCE_T112_CONFIRMED_LATE);
    audit_log::append_tx(
        tx,
        "node_state",
        fiscal_number,
        EVENT_CODES_REQUEST_CLEARED,
        Severity::Info,
        None,
        Some(&row.to_string()),
    )
    .await?;
    Ok(())
}

/// The write of a request confirmed late, inside the caller's transaction: the seed advances to the
/// request by a compare-and-set on the seed it was built on, and [`record_confirmed_late_tx`] writes
/// the witness and the Info row (`row`, from [`cleared_row`]). `false`: the seed is another one —
/// nothing written. Refused over a document in flight (the S7-2 fence). Two callers hold the proof
/// that the tax service took the request: [`clear_locked`] (its latest check) and the held resolver
/// (its latest check, and its refusal of the receipt held behind the request).
pub(crate) async fn confirm_late_tx(
    tx: &mut crate::db::tx::WriteTxConn<'_>,
    fiscal_number: &str,
    ambiguity: &Ambiguity,
    row: serde_json::Value,
) -> anyhow::Result<bool> {
    // The fail-closed fence of the success path, in this envelope too.
    if delivery_reservation::fn_fence_active_tx(tx, fiscal_number)
        .await
        .map_err(anyhow::Error::from)?
    {
        return Err(anyhow::anyhow!(
            "code request clear refused: FN {fiscal_number} has an active delivery \
             reservation (S7-2 fence)"
        ));
    }
    let new_seed = &ambiguity.request_sha256;
    if !node_state::cas_last_known_xml_sha_tx(
        tx,
        fiscal_number,
        ambiguity.built_on.as_ref(),
        new_seed,
    )
    .await
    .map_err(anyhow::Error::from)?
    {
        return Ok(false);
    }
    // The witness exactly as the success path writes it: the ordinal the NEXT
    // document takes, read in this transaction under the caller's lease.
    let next_lnd = node_state::get_tx(tx, fiscal_number)
        .await
        .map_err(anyhow::Error::from)?
        .ok_or_else(|| anyhow::anyhow!("node_state row missing for {fiscal_number}"))?
        .next_lnd;
    record_confirmed_late_tx(tx, fiscal_number, next_lnd, new_seed, row).await?;
    Ok(true)
}

/// Settle `ambiguity` by asking the tax service. The CALLER holds the register's write lease and
/// has applied [`refuse_before_the_wire`]; `seed_now` is the chain seed it read under that lease.
///
/// - `seed_now` IS the request's hash → settled as it stands: the Info row
///   `outcome: "already_there"`, nothing asked, nothing else;
/// - `seed_now` is not the seed the request was built on (documents were issued, or another mover
///   ran, since) → nothing asked, nothing written;
/// - `lastChk` (outside any transaction — frozen invariant #1), read against the request
///   ([`tax_answer`], `Subject::Request`);
/// - it IS the request → ONE write transaction: the seed advances to it by a
///   compare-and-set on `seed_now` (a seed moved meanwhile is not overwritten and nothing is
///   written), the `chain_seed_transitions` witness at the ordinal the next document takes (source
///   `T112_CONFIRMED_LATE`), the Info row `outcome: "processed"`. No codes: none arrived;
/// - it is what the request was built on — for a request built on nothing, no document of the
///   register at all → the Info row `outcome: "not_processed"`, nothing else —
///   only when the loss is [`NOT_PROCESSED_MIN_GAP_SECS`] old or more; inside the gap the request
///   may still be in progress at the tax service, and nothing is written;
/// - anything else (behind, another check, no answer, one that says nothing) → nothing of the
///   request written: it stays outstanding.
///
/// `question`: ask now, or the answer a caller already holds (the start's tip guard and the
/// recheck of its block — one question, one answer, so the clear and the guard can never judge
/// two different answers).
#[allow(clippy::too_many_arguments)]
async fn clear_locked(
    pool: &SqlitePool,
    question: Question<'_>,
    fiscal_number: &str,
    ambiguity: &Ambiguity,
    seed_now: Option<[u8; 32]>,
    trigger: &'static str,
    requested_by: RequestedBy,
) -> Result<ClearOutcome, ReplenishError> {
    let payload = |outcome: &str, last_chk_id: Option<&str>| {
        cleared_row(
            fiscal_number,
            ambiguity,
            outcome,
            last_chk_id,
            trigger,
            requested_by,
        )
    };
    if seed_now == Some(ambiguity.request_sha256) {
        audit_log::append(
            pool,
            "node_state",
            fiscal_number,
            EVENT_CODES_REQUEST_CLEARED,
            Severity::Info,
            None,
            Some(&payload("already_there", None).to_string()),
        )
        .await
        .map_err(ReplenishError::Db)?;
        return Ok(ClearOutcome::AlreadyThere);
    }
    if seed_now != ambiguity.built_on {
        return Ok(ClearOutcome::StillOutstanding(
            "the chain seed has moved since the request was made".to_string(),
        ));
    }
    let asked = match question {
        Question::Answered(raw) => Asked::without_words(raw.clone()),
        Question::Ask { dps, sign_ctx } => {
            // `rro_fn_sign` is time-stamped inside: built fresh for this one question.
            match crate::runtime::key_loader::build_fn_sign(&sign_ctx.session, fiscal_number) {
                Ok(fn_sign) => tax_answer::ask_whole(dps, &fn_sign).await,
                Err(e) => {
                    return Ok(ClearOutcome::StillOutstanding(format!(
                        "the register's signature for the question could not be built: {e:?}"
                    )))
                }
            }
        }
        Question::AskSigned { dps, fn_sign } => tax_answer::ask_whole(dps, fn_sign).await,
    };
    let subject = Subject::Request {
        sha256: ambiguity.request_sha256,
        built_on: ambiguity.built_on,
    };
    let about = About::nobody_waits(fiscal_number, "lost_code_request");
    let reading = read_and_record(pool, &about, &subject, &asked)
        .await
        .map_err(ReplenishError::Db)?
        .reading;
    let last_chk_id = asked.shown_id();
    if reading == Reading::This {
        let new_seed = ambiguity.request_sha256;
        let request = ambiguity.clone();
        let fn_id = fiscal_number.to_string();
        let row = payload("processed", last_chk_id);
        let applied = with_immediate(pool, move |tx| {
            Box::pin(async move { confirm_late_tx(tx, &fn_id, &request, row).await })
        })
        .await
        .map_err(ReplenishError::Internal)?;
        return Ok(if applied {
            ClearOutcome::Processed { new_seed }
        } else {
            ClearOutcome::StillOutstanding(
                "the chain seed moved while the tax service was being asked".to_string(),
            )
        });
    }
    let still_what_it_was_built_on = matches!(
        reading,
        Reading::Predecessor
            | Reading::Empty {
                nothing_before: true
            }
    );
    if still_what_it_was_built_on {
        // The ruling of 2026-12-21: "not processed" is a conclusion from ABSENCE, and absence
        // inside the gap proves nothing — the tax service may still be processing the request.
        if ambiguity.age_secs < NOT_PROCESSED_MIN_GAP_SECS {
            return Ok(ClearOutcome::StillOutstanding(format!(
                "the tax service's latest check is still the one the request was built on, \
                 {}s after the loss — too soon to conclude it was not processed (it may still be \
                 in progress there; {NOT_PROCESSED_MIN_GAP_SECS}s are waited)",
                ambiguity.age_secs
            )));
        }
        audit_log::append(
            pool,
            "node_state",
            fiscal_number,
            EVENT_CODES_REQUEST_CLEARED,
            Severity::Info,
            None,
            Some(&payload("not_processed", last_chk_id).to_string()),
        )
        .await
        .map_err(ReplenishError::Db)?;
        return Ok(ClearOutcome::NotProcessed);
    }
    let shown = last_chk_id.map(|id| format!(" {id}")).unwrap_or_default();
    Ok(ClearOutcome::StillOutstanding(match reading {
        Reading::NoAnswer | Reading::SaysNothing(_) | Reading::Refused { .. } => format!(
            "the tax service's latest check{shown} could not be read: {}",
            asked.reason()
        ),
        other => format!(
            "the tax service's latest check{shown} is neither the request nor the check it was \
             built on ({other:?})"
        ),
    }))
}

/// Settle the register's outstanding ambiguity, if it has one, by asking the tax service — the
/// entry for a caller that is not making a request (the service's automatic tick). `Ok(None)`:
/// nothing outstanding, nothing asked.
///
/// Takes the register's write lease itself (frozen invariant #2), refuses as a request does
/// before the wire (an undelivered offline backlog, a document in flight — nothing asked), and
/// then follows [`clear_locked`]'s rule: the wire call outside any transaction, the writes in one
/// short transaction (invariant #1).
pub async fn clear_ambiguity(
    app: &App,
    dps: &dyn DpsChannel,
    sign_ctx: &SigningContext,
    fiscal_number: &str,
    requested_by: RequestedBy,
) -> Result<Option<ClearOutcome>, ReplenishError> {
    let _gate = app.acquire_fn_gate(fiscal_number).await;
    let pool = app.db();
    let Some(ambiguity) = outstanding_ambiguity(pool, fiscal_number)
        .await
        .map_err(ReplenishError::Db)?
    else {
        app.unsettled_codes().clear(fiscal_number);
        return Ok(None);
    };
    refuse_before_the_wire(pool, fiscal_number).await?;
    let ns = node_state::get(pool, fiscal_number)
        .await
        .map_err(ReplenishError::Db)?
        .ok_or(ReplenishError::NodeStateMissing)?;
    let outcome = clear_locked(
        pool,
        Question::Ask { dps, sign_ctx },
        fiscal_number,
        &ambiguity,
        ns.last_known_unsigned_xml_sha256,
        TRIGGER_SERVICE_TICK,
        requested_by,
    )
    .await?;
    if outcome.is_settled() {
        app.unsettled_codes().clear(fiscal_number);
    }
    Ok(Some(outcome))
}

/// Settle a lost code-request answer BEFORE a document of `fiscal_number` is signed for ONLINE
/// issuance — called by the write path (`inline::run_staged`) for a MARKED register, under the
/// register's write lease the caller holds (never taken here a second time), before anything of the
/// document exists.
///
/// The ledger first: a request that left without an outcome on record becomes a lost answer
/// ([`a_dead_request_is_a_lost_answer`]) — for an offline document too, so that the drain finds it.
/// Then: nothing outstanding ([`outstanding_ambiguity`]) → the mark is cleared, nothing asked. A
/// register that is not `ONLINE` issues nothing online now → nothing asked, the mark stays for the
/// next online document. Otherwise the clear's own rule and preconditions
/// ([`refuse_before_the_wire`], [`clear_locked`]): the question outside any transaction (invariant
/// #1), the writes in the clear's own short transaction.
///
/// Returns nothing on purpose: the document goes on whatever happened here. A fault of the step is
/// logged; nothing but the clear's own row is written.
pub(crate) async fn settle_before_document(
    pool: &SqlitePool,
    dps: &dyn DpsChannel,
    fn_sign: &CheckSignBlob,
    marks: &UnsettledCodesMarks,
    fiscal_number: &str,
) {
    let settled: Result<Option<ClearOutcome>, ReplenishError> = async {
        // The mark may stand for a request that left and whose outcome this process could not
        // record: its intent is all there is of it, and without this the read below finds nothing.
        a_dead_request_is_a_lost_answer(pool, fiscal_number)
            .await
            .map_err(ReplenishError::Db)?;
        let Some(ambiguity) = outstanding_ambiguity(pool, fiscal_number)
            .await
            .map_err(ReplenishError::Db)?
        else {
            marks.clear(fiscal_number);
            return Ok(None);
        };
        let ns = node_state::get(pool, fiscal_number)
            .await
            .map_err(ReplenishError::Db)?
            .ok_or(ReplenishError::NodeStateMissing)?;
        if ns.mode != NodeMode::Online {
            return Ok(None);
        }
        refuse_before_the_wire(pool, fiscal_number).await?;
        clear_locked(
            pool,
            Question::AskSigned { dps, fn_sign },
            fiscal_number,
            &ambiguity,
            ns.last_known_unsigned_xml_sha256,
            TRIGGER_BEFORE_DOCUMENT,
            RequestedBy::Service,
        )
        .await
        .map(Some)
    }
    .await;
    match settled {
        Ok(None) => {}
        Ok(Some(ClearOutcome::StillOutstanding(reason))) => tracing::info!(
            fiscal_number,
            %reason,
            "a lost code-request answer is still not settled; the document goes on as it is"
        ),
        Ok(Some(outcome)) => {
            marks.clear(fiscal_number);
            tracing::info!(
                fiscal_number,
                ?outcome,
                "a lost code-request answer was settled before the document"
            );
        }
        Err(error) => tracing::warn!(
            fiscal_number,
            %error,
            "a lost code-request answer could not be settled before the document; the document \
             goes on as it is"
        ),
    }
}

/// Bring the register's in-memory mark in line with the ledger: marked exactly when an ambiguity is
/// outstanding. For the start (the mark does not survive a restart) and for a settle that holds the
/// pool only. Asks nobody. The caller puts a dead intent on record first
/// ([`a_dead_request_is_a_lost_answer`], under the register's lease — which the start does not hold
/// here): this read does not see one and would clear the mark that stands for it. A ledger that
/// could not be read marks the register: worth asking, and the step reads the ledger again.
pub(crate) async fn mark_from_the_ledger(
    pool: &SqlitePool,
    marks: &UnsettledCodesMarks,
    fiscal_number: &str,
) {
    match outstanding_ambiguity(pool, fiscal_number).await {
        Ok(None) => marks.clear(fiscal_number),
        Ok(Some(_)) => marks.set(fiscal_number),
        Err(error) => {
            tracing::warn!(
                fiscal_number,
                %error,
                "whether a lost code-request answer is outstanding could not be read"
            );
            marks.set(fiscal_number);
        }
    }
}

/// Item 4(d) — the START settles an outstanding ambiguity with the answer it already has: the
/// boot tip guard and the recheck of its block call this with their own `lastChk` answer, right
/// BEFORE they judge it (`tip_consistency`). One question, one answer — no second `lastChk` at
/// boot, and no window in which the clear's question fails while the guard's succeeds and blocks.
///
/// `raw`: the answer. One that names nothing (none, one that says nothing, a refusal) settles
/// nothing (the guard then defers or judges as it does today). The same
/// rule as every clear ([`clear_locked`]): processed → the seed, the witness and the Info row, in
/// one transaction, and the guard then finds the tax service's tip to be ours; not processed →
/// the Info row, and the guard judges as usual; anything else → nothing written. The refusals
/// before the wire apply (an undelivered backlog, a document in flight: nothing written — an
/// offline backlog chained past the request is a later slice's).
///
/// Runs under the caller's reconcile guard (the start, the operator's recheck); the write is a
/// compare-and-set on the seed the request was built on, outside any wire call (invariant #1).
/// Never sends anything. A failure is logged and swallowed: the guard then judges as it did
/// before this existed.
pub async fn settle_with_latest_answer(
    pool: &SqlitePool,
    fiscal_number: &str,
    raw: &Raw,
    trigger: &'static str,
) {
    if matches!(
        raw,
        Raw::NoAnswer | Raw::SaysNothing(_) | Raw::Refused { .. }
    ) {
        return;
    }
    let settled = async {
        let Some(ambiguity) = outstanding_ambiguity(pool, fiscal_number)
            .await
            .map_err(ReplenishError::Db)?
        else {
            return Ok(None);
        };
        refuse_before_the_wire(pool, fiscal_number).await?;
        let ns = node_state::get(pool, fiscal_number)
            .await
            .map_err(ReplenishError::Db)?
            .ok_or(ReplenishError::NodeStateMissing)?;
        clear_locked(
            pool,
            Question::Answered(raw),
            fiscal_number,
            &ambiguity,
            ns.last_known_unsigned_xml_sha256,
            trigger,
            RequestedBy::Service,
        )
        .await
        .map(Some)
    }
    .await;
    match settled {
        Ok(Some(ClearOutcome::Processed { .. })) => tracing::info!(
            fiscal_number,
            trigger,
            "a lost code-request answer: the tax service processed the request — the chain seed \
             follows it"
        ),
        Ok(_) => {}
        Err(error) => tracing::warn!(
            fiscal_number,
            trigger,
            %error,
            "a lost code-request answer could not be settled with this answer; it stays \
             outstanding"
        ),
    }
}

/// [`settle_with_latest_answer`] for a caller that holds the probe's outcome.
pub async fn settle_with_latest_check(
    pool: &SqlitePool,
    fiscal_number: &str,
    outcome: &crate::services::reconciliation::last_chk_probe::ProbeOutcome,
    trigger: &'static str,
) {
    settle_with_latest_answer(pool, fiscal_number, &Raw::from_probe(outcome), trigger).await;
}

// ── Service ─────────────────────────────────────────────────────────────────

/// Manual-trigger T=112 offline code replenish service.
///
/// No production callers in this slice (C4); the CLI trigger lands in C5.
/// Construct once per `App` lifetime; `replenish` is called on-demand.
pub struct OfflineCodeReplenishService {
    /// Gate source + DB pool.  `acquire_fn_gate` serialises against the
    /// write-path for the same FN (frozen invariant #2).
    app: App,
    /// DPS transport channel.  Must be `Arc` so the service is `Clone`able
    /// and the caller can share one channel across multiple FNs.
    dps: Arc<dyn DpsChannel>,
    /// Crypto provider + session for ATTACHED CAdES-BES signing of the T=112
    /// XML bytes.  Same seam as `stage_sign::run` (injected, not constructed
    /// inline).
    sign_ctx: Arc<SigningContext>,
}

impl OfflineCodeReplenishService {
    /// Construct the service.
    ///
    /// `app` provides the per-FN write gate AND the DB pool.
    /// `dps` is the production (or test-scripted) `DpsChannel`.
    /// `sign_ctx` is the signing context — the same one wired into the
    /// write-path's `stage_sign`.
    pub fn new(app: App, dps: Arc<dyn DpsChannel>, sign_ctx: Arc<SigningContext>) -> Self {
        Self { app, dps, sign_ctx }
    }

    /// Execute one T=112 replenish cycle for `fiscal_number`.
    ///
    /// See module docs for the full 7-step flow.
    ///
    /// # Arguments
    /// * `fiscal_number` — FN string (e.g. `"4000162280"`)
    /// * `tn` — tax number string (e.g. `"13667753"`)
    /// * `di` — document index (1-based; usually 1 for the first batch)
    /// * `size` — the stock of USABLE codes wanted (0 → `T112Build` error). The request asks for
    ///   that many plus the codes spent on documents the tax service will never be given
    ///   (`offline_sessions::codes_spent_never_delivered`), at most [`BATCH_CAP`]
    pub async fn replenish(
        &self,
        fiscal_number: &str,
        tn: &str,
        di: u32,
        size: u32,
    ) -> Result<ReplenishSummary, ReplenishError> {
        Self::replenish_signed_by(
            &self.app,
            self.dps.as_ref(),
            &self.sign_ctx,
            fiscal_number,
            tn,
            di,
            size,
            RequestedBy::Operator,
        )
        .await
    }

    /// [`Self::replenish`] with its three collaborators passed in — for a caller that holds
    /// them by reference and cannot hand over an `Arc<SigningContext>`: the running
    /// service's automatic replenish (`auto_replenish`) signs with the register's bound
    /// operator key, which lives in the bindings registry. The flow is the same, step for
    /// step. `requested_by` only labels the [`EVENT_CODES_RECEIVED`] audit row.
    #[allow(clippy::too_many_arguments)]
    pub async fn replenish_signed_by(
        app: &App,
        dps: &dyn DpsChannel,
        sign_ctx: &SigningContext,
        fiscal_number: &str,
        tn: &str,
        di: u32,
        size: u32,
        requested_by: RequestedBy,
    ) -> Result<ReplenishSummary, ReplenishError> {
        // ── Step 1: acquire per-FN single-writer lease ───────────────────
        // The gate is an in-process `tokio::sync::Mutex` held OUTSIDE every
        // `with_immediate` envelope (invariant #1 / fn_gate module contract).
        let _gate = app.acquire_fn_gate(fiscal_number).await;
        let watched = app.watch_registration(fiscal_number, dps);
        let dps: &dyn DpsChannel = &watched;

        // ── Step 2: read chain tip ────────────────────────────────────────
        let pool = app.db();
        let ns = node_state::get(pool, fiscal_number)
            .await
            .map_err(ReplenishError::Db)?
            .ok_or(ReplenishError::NodeStateMissing)?;
        if ns.mode == NodeMode::Deregistered {
            return Err(ReplenishError::RegisterDeregistered {
                fiscal_number: fiscal_number.to_string(),
            });
        }
        // The door of every code request. Readings are recorded under the lease of Step 1, so the
        // answer holds until the wire.
        if crate::services::registration_check::suspicion_stands(pool, fiscal_number)
            .await
            .map_err(ReplenishError::Db)?
        {
            return Err(ReplenishError::RegistrationNotConfirmed {
                fiscal_number: fiscal_number.to_string(),
            });
        }

        // ── Step 2b: bd PRRO_GATE-knk — refuse on a diverged chain, BEFORE the wire ──
        //
        // The `<MAC>` built below is exactly `mac_hex`. An offline document advances that seed at
        // `OFFLINE_LOCAL_ACK` — at LOCAL issuance, before DPS ever sees the document. So while an
        // undrained offline backlog rests, `mac_hex` is a value DPS has never accepted.
        //
        // SETTLED LIVE 2026-08-01 against the TEST cabinet
        // (`tests/live_probe_knk_t112_foreign_mac.rs`, FN 4000162280): DPS DOES chain-check the
        // T=112 request. Handed a never-seen `<MAC>` it answers, verbatim,
        //   Server { code: -12, message: "ERROR_BAD_HASH_PREV  store abc15386…5531 chk 6aa74325…dbac" }
        // and its own tip does NOT move. The replenish is therefore not merely likely to fail — it
        // is GUARANTEED to, and it fails expensively: `-12` routes to `MacReseedPending` → node
        // `STOP_MODE`, with nothing anywhere telling the operator that the remedy is to drain.
        //
        // The wedge lands exactly when it hurts most: the pressure to replenish PEAKS at the end of
        // an outage, when the backlog is largest. And the only production caller is the admin CLI,
        // which requires `prro serve` to be STOPPED and does not reconcile — so
        // "stop serve → request codes → start serve → drain" is the natural operator flow AND the
        // counterexample's order, across a process boundary with the backlog durable in SQLite.
        //
        // This is a REFUSAL, not a chain fence: the earlier P1 reading (DPS accepts, its tip moves,
        // the whole locally-issued backlog becomes unsendable) was REFUTED by that same probe.
        //
        // Placement is load-bearing and is what the `stub.calls().is_empty()` pins assert: BEFORE
        // the XML build, the sign, and the DPS call. The S7-2 delivery-reservation fence below is
        // NOT a substitute — it lives inside the persist envelope, i.e. it only fires once DPS has
        // already answered `-12`. Invariant #1 is preserved: this is a read-only query outside any
        // transaction; invariant #2 holds because it runs under the `acquire_fn_gate` lease taken
        // in Step 1, so no document can cross `OFFLINE_LOCAL_ACK` between this count and the send.
        //
        // ── Step 2b: S7-2 delivery fence, BEFORE the wire (bd PRRO_GATE-2fr) ──
        //
        // The fence inside the persist envelope below is the fail-closed authority, and it stays.
        // What it cannot be is the FIRST check: it runs after `ask_offline_codes`, so on the fence
        // path DPS has already processed the request and re-based its chain onto it — while we
        // persist nothing at all. Our tip then trails theirs and the next document earns `-12`,
        // which is a fork produced BY the guard that exists to prevent forks.
        //
        // Found generatively (invariant fuzzer, peer-tip axis phase D). The comment on the
        // in-envelope check calls it a guard "against a fork at cutover" — true of a LOCAL fork,
        // structurally impossible for the peer's, since by the time it runs the peer has moved.
        //
        // Same shape and the same soundness argument as the undrained-backlog guard above: a
        // read-only query outside any transaction (invariant #1), under the `acquire_fn_gate`
        // lease taken in Step 1 (invariant #2), so no reservation can appear between this read and
        // the send. The tx-bound check re-asks under `BEGIN IMMEDIATE` regardless.
        //
        // Both checks live in ONE helper, [`refuse_before_the_wire`], which the clear of a lost
        // answer applies too: the backlog first, then the fence, as before.
        refuse_before_the_wire(pool, fiscal_number).await?;

        // ── Step 2c: an earlier request's LOST answer is settled first ──
        //
        // While it is outstanding the tax service's tip may be that request's hash while our seed
        // is still the one it was built on; a request built now would carry a seed that may be
        // stale. So it is settled by asking the tax service (`clear_locked`, under this lease,
        // the wire call outside any transaction) BEFORE the request is built — and if it cannot
        // be settled, nothing is built, signed or sent: a refusal, not an error row.
        //
        // A request whose process died is one of them (bd PRRO_GATE-ch3j): the manual command with
        // the service stopped comes here without any start's reconciliation, and an intent without
        // an outcome would be passed by — this request built on the seed the dead one has moved the
        // tax service off. Recorded here, before this request's own intent; no live request can be
        // taken for a dead one, this call holds the lease and the process holds the database.
        a_dead_request_is_a_lost_answer(pool, fiscal_number)
            .await
            .map_err(ReplenishError::Db)?;
        mark_from_the_ledger(pool, app.unsettled_codes(), fiscal_number).await;
        let mut seed_now = ns.last_known_unsigned_xml_sha256;
        if let Some(ambiguity) = outstanding_ambiguity(pool, fiscal_number)
            .await
            .map_err(ReplenishError::Db)?
        {
            match clear_locked(
                pool,
                Question::Ask { dps, sign_ctx },
                fiscal_number,
                &ambiguity,
                seed_now,
                TRIGGER_BEFORE_REQUEST,
                requested_by,
            )
            .await?
            {
                ClearOutcome::Processed { new_seed } => seed_now = Some(new_seed),
                ClearOutcome::NotProcessed | ClearOutcome::AlreadyThere => {}
                ClearOutcome::StillOutstanding(reason) => {
                    return Err(ReplenishError::PendingClear {
                        fiscal_number: fiscal_number.to_string(),
                        reason,
                    })
                }
            }
        }
        // Nothing is outstanding from here on: settled just now, or nothing was.
        app.unsettled_codes().clear(fiscal_number);
        let mac_hex: String = seed_now.as_ref().map(|s| hex_of(s)).unwrap_or_default();
        // What the AMBIGUOUS row records if this request's answer is lost (read under the lease,
        // before the wire): the newest document the tax service has accepted.
        let accepted_lnd = newest_accepted_lnd(pool, fiscal_number)
            .await
            .map_err(ReplenishError::Db)?;

        // ── Step 2d: how many to ask for (bd PRRO_GATE-3ckw) ──────────────
        // The tax service tops the register's whole unused stock up TO the size asked for, and the
        // codes on documents it will never be given stay in that stock: they are asked for on top
        // of the `size` usable ones wanted. Read under the lease of Step 1, outside any
        // transaction. Zero stays zero: the builder refuses it.
        let dead_codes = offline_sessions::codes_spent_never_delivered(pool, fiscal_number)
            .await
            .map_err(ReplenishError::Db)?;
        let asked = match size {
            0 => 0,
            wanted => (i64::from(wanted) + dead_codes).min(BATCH_CAP) as u32,
        };

        // ── Step 3: build T=112 request XML ──────────────────────────────
        let request = t112::build_t112_request(
            fiscal_number,
            tn,
            di,
            asked,
            t112::kyiv_comp_date_now(),
            &mac_hex,
        )
        .map_err(ReplenishError::T112Build)?;

        // ── Step 4: sign XML bytes OUTSIDE any DB transaction ────────────
        // ATTACHED CAdES-BES, same profile as receipt signing in stage_sign.
        let signed = sign_ctx
            .provider
            .sign_cms_detached(SignCmsRequest {
                session: &sign_ctx.session,
                canonical_xml: request.xml.as_bytes(),
                profile: sign_ctx.profile,
            })
            .await
            .map_err(ReplenishError::Sign)?;

        // ── Step 5: call DPS OUTSIDE any DB transaction ───────────────────
        // GrpcDpsChannel::ask_offline_codes asserts !in_with_immediate at
        // entry (C1 invariant guard); test stubs do not assert but the
        // call-log pin (test g) verifies ordering.
        let envelope = CheckEnvelope {
            rro_fn: fiscal_number.to_string(),
            date_time: request.comp_date,
            check_sign: signed.0,
            local_number: di as i32,
            check_type: DpsCheckType::ServiceChk,
            id_offline: String::new(),
            id_cancel: String::new(),
        };

        // ── Step 4b: the intent, before the wire (bd PRRO_GATE-ch3j) ──────
        // The request moves the tax service's chain tip when it is taken. If the process dies
        // inside the call this row is all that explains the tip afterwards
        // (`a_dead_request_is_a_lost_answer`), so without it on record nothing is sent. Its own
        // short transaction, committed before the call (invariant #1); nothing between it and the
        // call can fail, and every answer of the call writes an outcome row of the same hash.
        let request_sha256: [u8; 32] = Sha256::digest(request.xml.as_bytes()).into();
        let intent = serde_json::json!({
            "fiscal_number": fiscal_number,
            "request_sha256": hex_of(&request_sha256),
            "built_on": seed_now.as_ref().map(|s| hex_of(s)),
            "accepted_lnd": accepted_lnd,
            "asked_by": requested_by.asked_by(),
            "wanted": size,
            "asked": asked,
            "dead_codes": dead_codes,
        })
        .to_string();
        let intent_fn = fiscal_number.to_string();
        with_immediate(pool, move |tx| {
            Box::pin(async move {
                audit_log::append_tx(
                    tx,
                    "node_state",
                    &intent_fn,
                    EVENT_CODES_REQUEST_INTENT,
                    Severity::Info,
                    None,
                    Some(&intent),
                )
                .await?;
                Ok(())
            })
        })
        .await
        .map_err(ReplenishError::IntentNotRecorded)?;

        let answer = dps.ask_offline_codes(envelope).await;

        // Step 7, the request the tax service surely did not take — it never left, or it was
        // refused (the classification of a document's send): NO persist, NO seed advance, nothing
        // to settle.
        let mut row = serde_json::json!({
            "fiscal_number": fiscal_number,
            "requested_by": requested_by.as_str(),
            "request_sha256": hex_of(&request_sha256),
            "wanted": size,
            "asked": asked,
            "dead_codes": dead_codes,
        });
        let not_taken = match &answer {
            Err(e) => match e.code_request_failure() {
                CodeRequestFailure::NeverLeft => {
                    row["error"] = e.to_string().into();
                    Some((
                        EVENT_CODES_REQUEST_NOT_SENT,
                        ReplenishError::NotSent(e.to_string()),
                    ))
                }
                CodeRequestFailure::Refused { code, message } => {
                    row["dps_code"] = code.into();
                    row["dps_message"] = message.into();
                    Some((
                        EVENT_CODES_REQUEST_REFUSED,
                        ReplenishError::DpsServer {
                            code,
                            message: message.to_string(),
                        },
                    ))
                }
                CodeRequestFailure::MayHaveBeenTaken => None,
            },
            Ok(_) => None,
        };
        if let Some((event, error)) = not_taken {
            if !record_unaccepted(pool, fiscal_number, event, Severity::Warning, row).await {
                // No outcome on record: see the storing transaction below.
                app.unsettled_codes().set(fiscal_number);
            }
            return Err(error);
        }

        let codes_resp = match answer {
            Ok(r) => r,
            Err(e) => {
                // Step 7 (transport error/timeout): ambiguous — we cannot tell
                // whether DPS processed the request. NO retry, NO persist: a
                // byte-identical resend risks double-allocation on an endpoint
                // that is not proven idempotent (RULING 2 §1,
                // `docs/RULINGS_2026-07-10_SHIFT_T112_AUTOZ.md`).
                //
                // ── What a lost response COSTS on the DPS side: MEASURED ──
                // Two mutually exclusive hypotheses were on record, and until
                // 2026-07-31 BOTH were written down as if they were fact:
                //   (H1) each call allocates a FRESH range → a lost response
                //        leaks that range server-side (asserted right here).
                //   (H2) DPS RE-ISSUES allocated-but-unconsumed codes on the
                //        next T=112, so nothing is stranded.
                // The RULING 2 §4 live capture ran on 2026-07-31 and supports
                // **H2**: after a T=112 that DPS demonstrably PROCESSED (it had
                // begun replying when the connection was torn down), a fresh
                // T=112 returned the SAME unconsumed code. Nothing leaked, so a
                // flapping link does NOT burn a range per break and the offline
                // code-reserve floor (bd PRRO_GATE-255) is not eaten by it.
                // Limit worth keeping in view: N=1 — supported, not proven.
                // Log + method: bd PRRO_GATE-2ds; harness
                // tests/live_capture_ambiguous_t112.rs.
                // The fuzzer still does not emit an ambiguous T=112 leaf: the
                // evidence exists now, but the model has not been taught what it
                // implies, and one observation is thin ground for a generative
                // pin. Re-enabling it is tracked, not automatic.
                //
                // ── The chain fork, and why it does NOT self-heal ──
                //
                // RETRACTION 2026-07-31 (same day it was written): the text
                // below claimed `-12` routes to the AUTOMATIC bounded
                // MacRecovery, that guard-B is never consulted, and that this
                // path cannot deadlock. All false post-CS-3 S7-1, which RETIRED
                // the inline MAC-orchestrator loop. `-12` is now a
                // MacReseedPending HELD (node STOP_MODE, doc rests SENDING under
                // PENDING_APPLY, NO second wire) — pins
                // `minus_12_bad_hash_prev_records_held_stop_no_second_wire` and
                // `rc05_bad_hash_prev_held_stop_mode`. So `-12` IS the operator
                // MacReseed path and guard-B IS consulted.
                //
                // The deadlock is real and worse than a deadlock. Proven by
                // `hpc_t112_nc03::ambiguous_t112_leaves_the_minus_12_hold_unresolvable`:
                // guard-B accepts ONLY the stale Hp (the value known to be
                // wrong) and refuses Hs (the tip DPS actually holds), because
                // this arm writes no witness so `active_chain_tip` stays Hp.
                // The one action the operator may take re-installs the stale
                // tip, so the next send earns `-12` again — a loop with no exit.
                // Tracked as bd PRRO_GATE-3uo (P1). The sibling test
                // `guard_b_accepts_reseed_to_hs_rejects_hp` passes precisely
                // because there the T=112 SUCCEEDED and wrote the witness.
                //
                // (2026-12-21) The `-12` exit through guard-B stays, but a person is no longer the
                // only way out: this arm now records `sha256(request.xml)` (= `Hs`) and the seed
                // the request was built on in its AMBIGUOUS row — no seed write, the same append as
                // before — and asks the tax service's latest check at once (`clear_locked`): the
                // request itself → the seed advances to `Hs` with its witness, as a granted answer
                // would have moved it, and the next document chains onto the tip the tax service
                // holds; the seed it was built on → nothing moved; otherwise the ambiguity stays
                // outstanding and every later request settles it first (step 2c). The text below
                // is kept for the history of this arm. Formerly: "DO NOT add a write here. It
                // looked like this arm had to capture `sha256(request.xml)` (which IS `Hs`) before
                // dropping the request — but `Hs` is NOT lost. DPS names it in the `store` field
                // of the `-12` … The fix belongs in guard-B — accept a seed CORROBORATED by that
                // recorded `store`, in addition to `active_chain_tip`. An unrelated seed still
                // fails closed."
                //
                // The retracted text follows, kept so the error is legible:
                // ── (RETRACTED) why it self-heals WITHOUT an operator ──
                // If DPS did process, its tip advanced to sha256(request.xml)
                // while ours did not (we return before Step 6), so the next
                // fiscal send carries a stale previous_hash and earns `-12`
                // ERROR_BAD_HASH_PREV. That routes to the AUTOMATIC bounded
                // `MacRecovery` (`write_path::error_routing`), NOT to an
                // operator MacReseed: `mac_recovery::run_mac_recovery` extracts
                // the expected hash from the DPS error message itself and
                // re-drives attempt #2. So the MacReseed guard-B tip check
                // (`delivery_reservation` — the operator seed must equal
                // `active_chain_tip`) is never consulted here and CANNOT
                // deadlock this path, even though this arm writes no durable
                // seed witness (the bd PRRO_GATE-hpc witness is written only on
                // the SUCCESS path below). Verified, not assumed — the opposite
                // looked plausible.
                // The `"store "` parse that self-heal depends on is CONFIRMED
                // against live DPS (2026-07-31 capture, twice on different
                // hashes). Live shape — note the TWO spaces after the code name:
                //   ERROR_BAD_HASH_PREV  store <64 hex> chk <64 hex>
                // The same capture showed a T=112 DOES move the DPS tip, so the
                // fork above is real and this recovery path is load-bearing
                // rather than theoretical.
                let error = e.to_string();
                let ambiguity = Ambiguity {
                    request_sha256,
                    built_on: seed_now,
                    accepted_lnd,
                    // The loss of THIS call: its question is asked inside the gap, so it may
                    // conclude only "processed".
                    age_secs: 0,
                };
                record_unaccepted(
                    pool,
                    fiscal_number,
                    EVENT_CODES_REQUEST_AMBIGUOUS,
                    Severity::Critical,
                    serde_json::json!({
                        "fiscal_number": fiscal_number,
                        "error": error,
                        "reason": "no answer after the request was sent: whether the tax \
                                   service processed it (and moved its chain tip) is unknown",
                        "requested_by": requested_by.as_str(),
                        "request_sha256": hex_of(&ambiguity.request_sha256),
                        "built_on_seed": ambiguity.built_on.as_ref().map(|s| hex_of(s)),
                        "accepted_lnd": ambiguity.accepted_lnd,
                        "wanted": size,
                        "asked": asked,
                        "dead_codes": dead_codes,
                    }),
                )
                .await;
                // Once, in this same call, under the same lease: ask.
                let asked = clear_locked(
                    pool,
                    Question::Ask { dps, sign_ctx },
                    fiscal_number,
                    &ambiguity,
                    seed_now,
                    TRIGGER_ANSWER_LOST,
                    requested_by,
                )
                .await;
                // Not settled: the next online document asks first (`settle_before_document`).
                if !matches!(&asked, Ok(outcome) if outcome.is_settled()) {
                    app.unsettled_codes().set(fiscal_number);
                }
                return Err(match asked {
                    Ok(ClearOutcome::Processed { new_seed }) => {
                        ReplenishError::AnswerLostConfirmedLate {
                            error,
                            new_seed_hex: hex_of(&new_seed),
                        }
                    }
                    // The seed is the one this request was built on, so it is not its hash.
                    Ok(ClearOutcome::AlreadyThere) => ReplenishError::AnswerLostConfirmedLate {
                        error,
                        new_seed_hex: hex_of(&ambiguity.request_sha256),
                    },
                    Ok(ClearOutcome::NotProcessed) => ReplenishError::DpsTransport(format!(
                        "{error} — the tax service's latest check shows it did not process \
                         the request: nothing changed, codes may be requested again"
                    )),
                    Ok(ClearOutcome::StillOutstanding(reason)) => {
                        ReplenishError::DpsTransport(format!(
                            "{error} — whether the tax service processed the request is not \
                             settled yet ({reason}); the next request asks it first"
                        ))
                    }
                    Err(clear_error) => {
                        tracing::warn!(
                            fiscal_number,
                            %clear_error,
                            "the clear of a lost code-request answer failed; it stays \
                             outstanding"
                        );
                        ReplenishError::DpsTransport(error)
                    }
                });
            }
        };

        // ── Step 6: compute new chain seed ────────────────────────────────
        // C-i live proof (2026-07-07): DPS chain tip econtent == our request
        // XML verbatim; sha256 confirmed against the DPS cabinet.
        let new_seed: [u8; 32] = request_sha256;
        let new_seed_hex: String = new_seed.iter().map(|b| format!("{b:02x}")).collect();
        let codes = codes_resp.codes;
        let codes_received = codes.len();

        // ── Step 6 (cont.): persist codes + advance seed in ONE envelope ──
        let fn_id = fiscal_number.to_string();
        let inserted_summary = with_immediate(pool, move |tx| {
            Box::pin(async move {
                // CS-3 S7-2 — fail-closed FN fence: refuse the chain-seed advance while a
                // delivery reservation is in-flight (INACTIVE today; guards the tip against
                // a fork at cutover). This surface has NO equality gate → highest fork risk.
                if delivery_reservation::fn_fence_active_tx(tx, &fn_id)
                    .await
                    .map_err(anyhow::Error::from)?
                {
                    return Err(anyhow::anyhow!(
                        "replenish refused: FN {fn_id} has an active delivery reservation (S7-2 fence)"
                    ));
                }
                // insert_dps_codes_tx: INSERT OR IGNORE (dedupe-safe / INV-4).
                let ins = offline_sessions::insert_dps_codes_tx(tx, &fn_id, &codes)
                    .await
                    .map_err(anyhow::Error::from)?;

                // Advance the chain seed to sha256(request_xml).
                let updated = node_state::update_last_known_xml_sha_tx(tx, &fn_id, &new_seed)
                    .await
                    .map_err(anyhow::Error::from)?;

                if !updated {
                    // FN row disappeared between the read (step 2) and now —
                    // impossible under the gate + upsert contract, but fail-closed.
                    return Err(anyhow::anyhow!(
                        "replenish seed update returned false: node_state row missing for {}",
                        fn_id
                    ));
                }

                // ── bd PRRO_GATE-hpc: durable seed-transition witness ─────────
                // The seed just advanced to `Hs = sha256(request_xml)` — a
                // NON-DOCUMENT seed (no fiscal_documents row carries it).  Append
                // a durable witness so NC-03 boot / MacReseed guard-B / the
                // invariant_scan oracle (all folded through
                // `active_chain_tip_unsigned_xml_sha256`) can recover `Hs` after a
                // node_state loss.  Same `with_immediate` envelope as the seed
                // advance → no window where seed advanced but the witness did not
                // (atomicity is load-bearing; invariant #8 preserved — the seed
                // still advances via `update_last_known_xml_sha_tx`, the witness is
                // a sibling record, not a second seed authority).
                //
                // Invariant #2 (single-writer per FN) is LOAD-BEARING here: this
                // whole envelope runs under the replenish's `acquire_fn_gate`
                // lease, so no document can interleave between reading the FN's
                // `next_lnd` and the witness insert.  That is what makes
                // `lnd_at_write` sit in the SAME strictly-monotonic per-FN frame as
                // `fiscal_documents.lnd` (the ordinal the NEXT doc will take), which
                // the §4.2 strict-`>` tie-break relies on.  Invariant #1 preserved:
                // pure SQLite, no wire/crypto (the DPS call already returned above).
                let next_lnd = node_state::get_tx(tx, &fn_id)
                    .await
                    .map_err(anyhow::Error::from)?
                    .ok_or_else(|| {
                        anyhow::anyhow!(
                            "replenish witness: node_state row missing for {} \
                             (impossible under the FN gate)",
                            fn_id
                        )
                    })?
                    .next_lnd;
                chain_seed_transitions::insert_seed_transition_tx(
                    tx,
                    &fn_id,
                    next_lnd,
                    &new_seed,
                    chain_seed_transitions::SOURCE_T112,
                )
                .await
                .map_err(anyhow::Error::from)?;

                // The evidence row, in this same envelope: it commits exactly when the codes,
                // the seed advance and the witness do, and rolls back with them. Counts only —
                // no code values. A T=112 consumes no local number; `lnd_at_write` is the
                // witness's ordinal (the lnd the NEXT document takes), for correlation.
                let payload = serde_json::json!({
                    "fiscal_number": fn_id,
                    "codes_received": codes_received,
                    "inserted": ins.inserted,
                    "deduped": ins.deduped,
                    "lnd_at_write": next_lnd,
                    "requested_by": requested_by.as_str(),
                    "request_sha256": hex_of(&new_seed),
                    "wanted": size,
                    "asked": asked,
                    "dead_codes": dead_codes,
                });
                audit_log::append_tx(
                    tx,
                    "node_state",
                    &fn_id,
                    EVENT_CODES_RECEIVED,
                    Severity::Info,
                    None,
                    Some(&payload.to_string()),
                )
                .await
                .map_err(anyhow::Error::from)?;

                Ok(ins)
            })
        })
        .await
        .map_err(|error| {
            // Granted and not stored: the tax service's tip moved, ours did not, and the intent
            // has no outcome on record. In memory only (the database has just failed): the next
            // online document records the dead intent and asks first (`settle_before_document`).
            app.unsettled_codes().set(fiscal_number);
            ReplenishError::Internal(error)
        })?;

        Ok(ReplenishSummary {
            codes_received,
            inserted: inserted_summary.inserted,
            deduped: inserted_summary.deduped,
            new_seed_hex,
            request_xml: request.xml,
        })
    }
}
