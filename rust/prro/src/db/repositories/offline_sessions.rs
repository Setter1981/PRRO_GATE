//! Repository for `offline_sessions` + `offline_codes` (M3b W4 schema).
//!
//! Surfaces the OPENING → OPEN → DRAINING → CLOSED (+ ABORTED)
//! state machine for offline sessions, plus the atomic FN-scoped
//! code-pool primitives (`seed_code_range`, `acquire_code_tx`,
//! `list_pending_for_session`).
//!
//! ## Repository policy
//!
//! - **Every** mutating helper takes `&mut WriteTxConn<'_>` —
//!   callers obtain it from a `with_immediate` closure, which
//!   guarantees BEGIN IMMEDIATE envelope hygiene (no foreign IO
//!   inside; single-writer-per-FN via SQLite WAL RESERVED-lock
//!   serialisation).  This is the W5 review axis 2 ("all writes
//!   through `WriteTxConn` / `with_immediate`") — no exceptions
//!   for "admin seams"; if a future admin API wants pool-level
//!   ergonomics, it wraps the tx-bound primitive in a service
//!   method that opens `with_immediate` (see
//!   [`crate::services::offline_session::OfflineSessionService::seed_code_range`]).
//! - `list_pending_for_session` is a read; pool-bound.
//!
//! ## Typed-error surface (W5 review axis 4)
//!
//! Schema-enforced invariants from W4 are mapped to typed variants
//! of [`OfflineSessionError`] so callers can branch on the structural
//! condition (STOP_MODE / re-attempt / operator escalation) without
//! string-matching `anyhow` messages:
//!
//! | W4 schema enforcement                            | typed variant                                |
//! |--------------------------------------------------|----------------------------------------------|
//! | partial UNIQUE `ux_offline_active`               | [`OfflineSessionError::AnotherSessionActive`] |
//! | trigger `offline_codes_consumed_immutable`       | [`OfflineSessionError::OfflineCodeAlreadyConsumed`] |
//! | partial UNIQUE `ux_offline_codes_consumed_by_doc`| [`OfflineSessionError::OfflineCodeAlreadyConsumed`] |
//! | (no available codes for FN)                      | [`OfflineSessionError::CodePoolExhausted`]    |
//! | ABORTED transition without reason_abort          | [`OfflineSessionError::MissingReasonAbort`]   |
//!
//! Whitelist misses surface as [`TransitionOutcome::Forbidden`] (an
//! enum variant — typed, not anyhow) mirroring
//! `fiscal_documents::transition_state`; the service-layer caller
//! decides whether `Forbidden` is a caller bug or an expected race
//! and either way it's structurally distinguishable.

use crate::db::models::enums::OfflineSessionState;
use crate::db::models::ids::{DocumentId, OfflineSessionId};
use crate::db::repositories::fiscal_documents::{TransitionOutcome, NEVER_OWED_SQL, RULED_OUT_SQL};
use crate::db::tx::WriteTxConn;
use crate::db::types::{DbDocumentId, DbOfflineSessionId, DbOfflineSessionState};
use sqlx::SqlitePool;

/// Errors that callers of this repository may need to branch on.
///
/// `Database(sqlx::Error)` is the catch-all for sqlx errors that
/// don't match a known constraint signature; production callers
/// should `?`-propagate it.  All other variants identify a
/// schema-enforced or contract-level condition that the caller can
/// react to (e.g., enter STOP_MODE on `CodePoolExhausted`).
#[derive(Debug, thiserror::Error)]
pub enum OfflineSessionError {
    /// `ux_offline_active` partial UNIQUE fired: another session in
    /// OPENING / OPEN / DRAINING already exists for this FN.
    /// Surfaced from [`insert_opening`].
    #[error("another active offline session exists for fiscal_number={fiscal_number}")]
    AnotherSessionActive { fiscal_number: String },

    /// [`acquire_code_tx`] found zero rows with `consumed_at IS NULL`
    /// for the FN's code pool.  Operational meaning: node MUST
    /// enter STOP_MODE (M3b spec §5.5) — cannot continue offline
    /// fiscalisation without a code.
    #[error("offline code pool exhausted for fiscal_number={fiscal_number}")]
    CodePoolExhausted { fiscal_number: String },

    /// Either the W4 trigger `offline_codes_consumed_immutable` or
    /// the partial UNIQUE `ux_offline_codes_consumed_by_doc` fired.
    /// Both signal "this code is already taken" from different
    /// angles (immutability of the consumed row vs uniqueness of
    /// the doc-link).  Operational meaning: race / programming bug
    /// in caller; caller may retry against the next available code
    /// or escalate.
    #[error("offline code already consumed by another document")]
    OfflineCodeAlreadyConsumed,

    /// Caller attempted an ABORTED transition without supplying a
    /// non-empty `reason_abort` value.  The W4 schema permits NULL
    /// for back-compat with pre-W4 rows, but W5's helper enforces
    /// the requirement in Rust per operator review pin (memory
    /// `m3b-w5-review-criteria`).
    #[error("reason_abort is required for ABORTED transitions")]
    MissingReasonAbort,

    /// Unclassified sqlx error.  Includes connection failures, DB
    /// IO errors, and constraint violations that no typed-variant
    /// match recognised (e.g., FK errors which indicate programming
    /// bugs).
    #[error(transparent)]
    Database(#[from] sqlx::Error),
}

/// Input for [`insert_opening`].  Caller pre-generates the
/// `OfflineSessionId` so it can be returned synchronously from the
/// service-layer wrapper without a round-trip through the DB.
#[derive(Debug, Clone)]
pub struct NewOpeningSession<'a> {
    pub offline_session_id: OfflineSessionId,
    pub fiscal_number: &'a str,
    /// ISO-8601 timestamp string.  Pre-formatted by the caller (M3b
    /// keeps timestamp policy at the service layer where business
    /// time is canonical, see `services::write_path::stage_acquire`).
    pub opened_at: &'a str,
}

/// Result of [`acquire_code_tx`] on success.  Returned alongside
/// the chosen `code_lnd` is the `consumed_at` timestamp that the
/// DB stamped via `CURRENT_TIMESTAMP` so the service layer can
/// echo it back to the caller without a follow-up SELECT.
///
/// B8: `dps_code` is the opaque DPS-issued string that must appear in
/// `CheckEnvelope.id_offline` during drain (B8-3).  It is guaranteed
/// non-empty by the `AND dps_code IS NOT NULL` guard in `acquire_code_tx`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AcquiredCode {
    pub code_lnd: i64,
    pub consumed_at: String,
    /// The opaque DPS-issued offline code string (e.g. `"eYme-jhnkWQ"`).
    /// Always non-empty: `acquire_code_tx` only selects rows where
    /// `dps_code IS NOT NULL`.
    pub dps_code: String,
}

/// Whitelist of legal `offline_sessions.state` transitions.
///
/// Parallel shape to `fiscal_documents::allowed_transition` per M3b
/// plan §Task 5 line 451:
///
/// - `Opening → Open` (open succeeded, audit `OFFLINE_SESSION_OPENED`)
/// - `Open → Draining` (return-online detected, audit `OFFLINE_SESSION_DRAIN_STARTED`)
/// - `Draining → Closed` (drain complete, audit `OFFLINE_SESSION_CLOSED`)
/// - `Draining → Open` (bd `PRRO_GATE-e69` step 3: the drain interrupted while the tax service
///   cannot be asked — the register sells offline in the same session again; only
///   `offline_sync::drain_interrupt::interrupt` takes it, audit `OFFLINE_DRAIN_INTERRUPTED`)
/// - `Opening → Aborted` / `Open → Aborted` / `Draining → Aborted`
///   (operator / drain failure, audit `OFFLINE_SESSION_ABORTED`)
///
/// Every other pair is rejected with [`TransitionOutcome::Forbidden`]
/// before any DB call.
pub fn allowed_transition(from: OfflineSessionState, to: OfflineSessionState) -> bool {
    use OfflineSessionState::*;
    matches!(
        (from, to),
        (Opening, Open)
            | (Opening, Aborted)
            | (Open, Draining)
            | (Open, Aborted)
            | (Draining, Closed)
            | (Draining, Open)
            | (Draining, Aborted)
    )
}

/// INSERT a new session in OPENING state.
///
/// W4 schema enforces partial UNIQUE `ux_offline_active` on
/// `(fiscal_number) WHERE state IN ('OPENING','OPEN','DRAINING')` —
/// if any active session already exists for the FN, this INSERT
/// returns [`OfflineSessionError::AnotherSessionActive`].
pub async fn insert_opening(
    tx: &mut WriteTxConn<'_>,
    n: &NewOpeningSession<'_>,
) -> Result<(), OfflineSessionError> {
    let res = sqlx::query(
        "INSERT INTO offline_sessions (offline_session_id, fiscal_number, state, opened_at) \
         VALUES (?, ?, 'OPENING', ?)",
    )
    .bind(DbOfflineSessionId(n.offline_session_id))
    .bind(n.fiscal_number)
    .bind(n.opened_at)
    .execute(&mut **tx)
    .await;
    match res {
        Ok(_) => Ok(()),
        Err(e) => Err(classify_insert_opening_error(e, n.fiscal_number)),
    }
}

/// Atomic state transition for a single session row.
///
/// Whitelist gate runs BEFORE the DB call; an off-whitelist
/// transition returns `Ok(TransitionOutcome::Forbidden)` without
/// touching the DB.  Successful CAS returns `Applied`; CAS miss
/// triggers a follow-up existence check to disambiguate
/// `Conflict` (row exists but state diverged) from `NotFound`.
///
/// ## Column-population semantics (W4 columns + W5 helper contract)
///
/// Per operator review pin (memory `m3b-w5-review-criteria`):
/// each column has exactly one transition that stamps it; other
/// transitions leave the column untouched.
///
/// - `→ Draining`: stamps `drained_at = COALESCE(drained_at, CURRENT_TIMESTAMP)`
///   in the same UPDATE.  COALESCE preserves the original timestamp
///   on re-entry (defence-in-depth — the whitelist already forbids
///   re-entry into DRAINING, but if a future whitelist edit adds
///   such an edge the stamp stays correct).
/// - `→ Closed`: stamps `closed_at = COALESCE(closed_at, <now>)`.
///   Only DRAINING → CLOSED triggers this — `closed_at` is the
///   "normal shutdown" timestamp.  `<now>` is RFC 3339, the clock and
///   the form of `opened_at` (the session openers stamp their clock's
///   `now_utc().to_rfc3339()`): the 168h monthly budget
///   (`time_budget::compute_budgets_for_fn`) reads both as one interval.
///   It was SQLite's `CURRENT_TIMESTAMP` (`YYYY-MM-DD HH:MM:SS`), which
///   the budget's RFC 3339 reader could not parse — every CLOSED session
///   then counted as still open, up to `now`.
/// - `→ Aborted`: stamps `reason_abort = ?` (caller-supplied,
///   required non-empty; else [`OfflineSessionError::MissingReasonAbort`])
///   and `aborted_at = COALESCE(aborted_at, <now>)` (RFC 3339, like
///   `closed_at`; migration 047 — the end the monthly budget reads).
///   Does NOT stamp `closed_at` — operator pin: ABORTED is an
///   abnormal-exit state distinct from CLOSED; the absence of
///   `closed_at` is itself a structural signal that the session
///   did not complete normally.
/// - All other transitions: state-only UPDATE; no timestamp /
///   reason columns touched.
///
/// Branching in Rust (not SQL) keeps each arm's UPDATE simple and
/// matches the W3 pattern in `fiscal_documents::transition_state`.
///
/// `<now>` here is the wall clock; [`transition_state_at`] takes it from the caller — the
/// caller that has the clock the offline time limits are judged by passes that clock's now.
pub async fn transition_state(
    tx: &mut WriteTxConn<'_>,
    session_id: OfflineSessionId,
    from: OfflineSessionState,
    to: OfflineSessionState,
    reason_abort: Option<&str>,
) -> Result<TransitionOutcome, OfflineSessionError> {
    transition_state_at(tx, session_id, from, to, reason_abort, chrono::Utc::now()).await
}

/// [`transition_state`] stamping `closed_at` / `aborted_at` with `now` (RFC 3339, the form of
/// `opened_at`) instead of the wall clock: the session's end is a time the 168 h month is
/// computed from (`time_budget::compute_budgets_for_fn`), so it comes from the same clock as
/// the `now` the limit is judged at. `drained_at` stays SQLite's `CURRENT_TIMESTAMP`
/// (bookkeeping, read by no limit).
pub async fn transition_state_at(
    tx: &mut WriteTxConn<'_>,
    session_id: OfflineSessionId,
    from: OfflineSessionState,
    to: OfflineSessionState,
    reason_abort: Option<&str>,
    now: chrono::DateTime<chrono::Utc>,
) -> Result<TransitionOutcome, OfflineSessionError> {
    if !allowed_transition(from, to) {
        return Ok(TransitionOutcome::Forbidden);
    }
    // W5 helper contract: ABORTED transitions require a non-empty
    // reason.  Enforced in Rust because the W4 schema column is
    // nullable for back-compat with pre-W4 rows.
    if to == OfflineSessionState::Aborted && reason_abort.map(str::is_empty).unwrap_or(true) {
        return Err(OfflineSessionError::MissingReasonAbort);
    }

    let res =
        match to {
            OfflineSessionState::Draining => {
                sqlx::query(
                    "UPDATE offline_sessions \
                 SET state = ?, drained_at = COALESCE(drained_at, CURRENT_TIMESTAMP) \
                 WHERE offline_session_id = ? AND state = ?",
                )
                .bind(to.as_str())
                .bind(DbOfflineSessionId(session_id))
                .bind(from.as_str())
                .execute(&mut **tx)
                .await?
            }
            OfflineSessionState::Closed => {
                // The form and clock of `opened_at` (see the doc above).
                let closed_at = now.to_rfc3339();
                sqlx::query(
                    "UPDATE offline_sessions \
                 SET state = ?, closed_at = COALESCE(closed_at, ?) \
                 WHERE offline_session_id = ? AND state = ?",
                )
                .bind(to.as_str())
                .bind(closed_at)
                .bind(DbOfflineSessionId(session_id))
                .bind(from.as_str())
                .execute(&mut **tx)
                .await?
            }
            OfflineSessionState::Aborted => {
                // Per operator review pin: ABORTED does NOT stamp
                // closed_at — closed_at is reserved for the normal CLOSED
                // exit; absence of closed_at is a structural signal
                // that the session did not complete normally.  It stamps
                // reason_abort and its OWN end mark, aborted_at
                // (migration 047, ruling 2026-12-12), in the form and from
                // the clock of opened_at / closed_at: without an end the
                // 168h monthly budget counted an ABORTED session up to
                // `now`, in every later month too.
                let aborted_at = now.to_rfc3339();
                sqlx::query(
                    "UPDATE offline_sessions \
                 SET state = ?, reason_abort = ?, aborted_at = COALESCE(aborted_at, ?) \
                 WHERE offline_session_id = ? AND state = ?",
                )
                .bind(to.as_str())
                .bind(reason_abort)
                .bind(aborted_at)
                .bind(DbOfflineSessionId(session_id))
                .bind(from.as_str())
                .execute(&mut **tx)
                .await?
            }
            // Opening / Open are arrival states (Open from Opening, Opening from
            // INSERT); they're never the `to` of a transition_state call once
            // OPENING is INSERT-stamped.  But we keep the arm so the helper is
            // total over the enum and a future whitelist extension (e.g.,
            // `Draining → Open` for retried-online) wouldn't silently drop the
            // CAS UPDATE.
            OfflineSessionState::Opening | OfflineSessionState::Open => sqlx::query(
                "UPDATE offline_sessions SET state = ? WHERE offline_session_id = ? AND state = ?",
            )
            .bind(to.as_str())
            .bind(DbOfflineSessionId(session_id))
            .bind(from.as_str())
            .execute(&mut **tx)
            .await?,
        };

    if res.rows_affected() == 1 {
        return Ok(TransitionOutcome::Applied);
    }
    // CAS missed — disambiguate row-missing vs state-diverged.
    // Same connection inside the same BEGIN IMMEDIATE tx via the
    // WriteTxConn Deref, so this SELECT cannot interleave with
    // another writer's INSERT/DELETE.
    let exists: Option<i64> =
        sqlx::query_scalar("SELECT 1 FROM offline_sessions WHERE offline_session_id = ? LIMIT 1")
            .bind(DbOfflineSessionId(session_id))
            .fetch_optional(&mut **tx)
            .await?;
    Ok(if exists.is_some() {
        TransitionOutcome::Conflict
    } else {
        TransitionOutcome::NotFound
    })
}

/// Idempotent INSERT OR IGNORE for every `(fiscal_number, code_lnd)`
/// in the inclusive range `[first_lnd ..= last_lnd]`.  Returns the
/// count of rows actually inserted (i.e., the count of codes that
/// were NOT already present).  An empty range (`first_lnd > last_lnd`)
/// is a no-op returning 0.
///
/// **Tx-bound** per W5 review axis 2: every write into
/// `offline_codes` must run inside a `with_immediate` envelope.
/// For service-layer ergonomics (admin / provisioning APIs that
/// don't already hold a `WriteTxConn`), see
/// [`crate::services::offline_session::OfflineSessionService::seed_code_range`]
/// — that wrapper opens its own envelope and delegates here.
///
/// Operator review pin (PR #54 Round 1 HIGH, 2026-05-15): an
/// earlier pool-bound shape was rejected as a discipline weakening.
/// Even at provisioning time when there is no concurrent writer,
/// keeping the primitive tx-bound preserves the compile-time
/// invariant that the WriteTxConn seal enforces.
pub async fn seed_code_range_tx(
    tx: &mut WriteTxConn<'_>,
    fiscal_number: &str,
    first_lnd: i64,
    last_lnd: i64,
) -> sqlx::Result<u64> {
    if first_lnd > last_lnd {
        return Ok(0);
    }
    // Recursive CTE generates the integer sequence `[first_lnd ..=
    // last_lnd]`, then INSERT OR IGNORE skips rows already present
    // (compound PK `(fiscal_number, code_lnd)` makes the IGNORE
    // deterministic per FN-pair).
    let res = sqlx::query(
        "WITH RECURSIVE seed(code_lnd) AS ( \
             VALUES (?) \
             UNION ALL SELECT code_lnd + 1 FROM seed WHERE code_lnd < ? \
         ) \
         INSERT OR IGNORE INTO offline_codes (fiscal_number, code_lnd) \
         SELECT ?, code_lnd FROM seed",
    )
    .bind(first_lnd)
    .bind(last_lnd)
    .bind(fiscal_number)
    .execute(&mut **tx)
    .await?;
    Ok(res.rows_affected())
}

/// The offline codes a document can take: unused, and issued by the tax service (`dps_code`) —
/// not the ordinal-only rows `seed-codes` writes (B8-1). ONE definition: the selection that
/// takes a code ([`acquire_code_tx`]) and the count of what is left to take ([`usable_codes`])
/// are both built from it.
const USABLE_CODE: &str = "consumed_at IS NULL AND dps_code IS NOT NULL";

/// How many offline codes the register has that a document can take ([`USABLE_CODE`]) — the ONE
/// count of free codes: the write path's gates and close reserve, "may it go offline" (the
/// automatic entry and a person's), the automatic code request, the status with its
/// `NO_OFFLINE_CODES`, the report to the collector and the doctor all ask it.
///
/// Not asked by the adoption (`reconciliation::adopt`), which counts the rows it would DELETE:
/// every unused one, usable or not.
pub async fn usable_codes(
    db: impl sqlx::SqliteExecutor<'_>,
    fiscal_number: &str,
) -> sqlx::Result<i64> {
    sqlx::query_scalar(&format!(
        "SELECT COUNT(*) FROM offline_codes WHERE fiscal_number = ? AND {USABLE_CODE}"
    ))
    .bind(fiscal_number)
    .fetch_one(db)
    .await
}

/// Atomically pick the lowest available `code_lnd` for the FN and
/// mark it consumed by `document_id`.
///
/// Single SQL statement (W5 review axis 3: "no SELECT-then-UPDATE").
/// The UPDATE's WHERE clause filters on `consumed_at IS NULL` AND
/// matches the lowest available `code_lnd` via a correlated
/// subquery; the `RETURNING` clause echoes the chosen `(code_lnd,
/// consumed_at)` pair.  If zero rows are matched (pool exhausted
/// for the FN), the result is an empty `RETURNING` and we return
/// [`OfflineSessionError::CodePoolExhausted`].
///
/// Concurrency: every caller runs inside `with_immediate` (BEGIN
/// IMMEDIATE), so SQLite WAL serialises writers via the RESERVED
/// lock.  Two `tokio::task`s on separate pool connections each
/// invoking this helper for the same FN will serialise at the tx
/// level — the first one acquires + commits, the second one starts
/// fresh and naturally picks the next available row (or sees an
/// empty pool and returns `CodePoolExhausted`).
///
/// Trigger / index error mapping:
///
/// - W4 trigger `offline_codes_consumed_immutable` would fire if a
///   caller passed a `document_id` that's somehow updating an
///   already-consumed row.  The single-statement UPDATE's WHERE
///   filter `consumed_at IS NULL` makes that case impossible by
///   construction — the row's `consumed_at` IS NULL pre-UPDATE,
///   so trigger's `WHEN OLD.consumed_at IS NOT NULL` is false.
///   The mapping below is defence-in-depth.
/// - W4 partial UNIQUE `ux_offline_codes_consumed_by_doc` would
///   fire if two distinct code rows tried to link the same
///   `consumed_by_document_id`.  This CAN happen under raw-SQL
///   misuse (not via this helper) — but if it ever surfaces here,
///   the mapping flags it as `OfflineCodeAlreadyConsumed` so the
///   caller can react without string-parsing sqlx error text.
pub async fn acquire_code_tx(
    tx: &mut WriteTxConn<'_>,
    fiscal_number: &str,
    document_id: DocumentId,
) -> Result<AcquiredCode, OfflineSessionError> {
    // B8-1: [`USABLE_CODE`] (`dps_code IS NOT NULL`) in both the outer WHERE and the
    // inner subquery ensures only DPS-issued real codes are acquired.  Drill rows
    // seeded via `seed_code_range_tx` (dps_code NULL) are deliberately skipped
    // — a pool containing only drill rows surfaces as `CodePoolExhausted`,
    // which the caller maps to `Refused(CodePoolExhausted)`.
    let row: Result<Option<(i64, String, String)>, sqlx::Error> = sqlx::query_as(&format!(
        // ordering-justified: the sub-select PROJECTS the very column it orders by
        // (`code_lnd`), so even if two rows tied the returned VALUE would be identical —
        // the result is deterministic regardless of which tied row the plan picks.
        "UPDATE offline_codes \
         SET consumed_at = CURRENT_TIMESTAMP, consumed_by_document_id = ? \
         WHERE fiscal_number = ? \
           AND {USABLE_CODE} \
           AND code_lnd = ( \
               SELECT code_lnd FROM offline_codes \
               WHERE fiscal_number = ? AND {USABLE_CODE} \
               ORDER BY code_lnd ASC LIMIT 1 \
           ) \
         RETURNING code_lnd, consumed_at, dps_code",
    ))
    .bind(DbDocumentId(document_id))
    .bind(fiscal_number)
    .bind(fiscal_number)
    .fetch_optional(&mut **tx)
    .await;

    match row {
        Ok(Some((code_lnd, consumed_at, dps_code))) => Ok(AcquiredCode {
            code_lnd,
            consumed_at,
            dps_code,
        }),
        Ok(None) => Err(OfflineSessionError::CodePoolExhausted {
            fiscal_number: fiscal_number.to_string(),
        }),
        Err(e) => Err(classify_acquire_error(e)),
    }
}

/// M3b W7 — read the FN's currently-active OPEN offline session.
///
/// Returns `Some(session_id)` if exactly one session for `fiscal_number`
/// is in state `OPEN`; returns `None` otherwise.  Strict `OPEN` filter
/// (not `OPEN|OPENING|DRAINING`) because W7's `stage_offline_ack`:
///   - sees OPENING only in a race window the W5
///     `OfflineSessionService::open_session` closes inside a single
///     `with_immediate` envelope (Opening → Open is atomic);
///   - DRAINING means W9 backlog drain is in progress — emitting
///     new `OFFLINE_LOCAL_ACK` docs into a draining session would
///     extend the drain set, which is W7-out-of-scope per operator
///     pin (memory `m3b-w7-review-criteria` criterion 6).
///
/// Tx-bound per W5 axis 2 — read inside the same `with_immediate`
/// envelope as the `acquire_code_tx` + transition composition, so
/// a concurrent session state flip can't slip between read and
/// write.
///
/// Schema guarantee: partial UNIQUE `ux_offline_active` (W4)
/// ensures at most one session in OPENING/OPEN/DRAINING per FN;
/// this query further narrows to OPEN, so at most one row possible.
pub async fn current_active_session_id_tx(
    tx: &mut WriteTxConn<'_>,
    fiscal_number: &str,
) -> sqlx::Result<Option<OfflineSessionId>> {
    Ok(sqlx::query_scalar::<_, DbOfflineSessionId>(
        "SELECT offline_session_id FROM offline_sessions \
         WHERE fiscal_number = ? AND state = 'OPEN' \
         LIMIT 1",
    )
    .bind(fiscal_number)
    .fetch_optional(&mut **tx)
    .await?
    .map(|w| w.0))
}

/// B10 (W10b) — tx-bound reader widened to `OPEN|DRAINING`, for the
/// drain-time DocType=10 (OFFLINE_SESSION_END) mint ONLY.
///
/// The END is minted at drain finalize, when the session is `DRAINING` (the
/// per-doc drain loop already flipped Open→Draining).  The strict-`OPEN`
/// [`current_active_session_id_tx`] therefore returns `None` at that point — the
/// exact reason the naive offline-sign path fails to stamp the END (dossier
/// §10 gate 3).  This widened reader is the sanctioned bypass: it is invoked
/// only from the boundary-END forced-resolve path (`stage_sign::
/// resolve_offline_dps_code_forced`), never from the regular SELL/RETURN sign
/// (which stays strict-OPEN so an in-progress drain does not extend the
/// backlog — W7 criterion 6).  Schema partial UNIQUE `ux_offline_active` still
/// guarantees at most one such row.
pub async fn current_open_or_draining_session_id_tx(
    tx: &mut WriteTxConn<'_>,
    fiscal_number: &str,
) -> sqlx::Result<Option<OfflineSessionId>> {
    Ok(sqlx::query_scalar::<_, DbOfflineSessionId>(
        "SELECT offline_session_id FROM offline_sessions \
         WHERE fiscal_number = ? AND state IN ('OPEN', 'DRAINING') \
         LIMIT 1",
    )
    .bind(fiscal_number)
    .fetch_optional(&mut **tx)
    .await?
    .map(|w| w.0))
}

/// M3b W9b §2.2 step 3 — pool-bound read of the FN's currently-active
/// session, widened to `OPEN|DRAINING`.
///
/// The drain orchestrator's prerequisites step must distinguish:
///   - state `OPEN`  → first drain entry; transition to DRAINING
///     before the per-doc loop.
///   - state `DRAINING` → re-entry (crash mid-drain OR multi-tick
///     orchestration); skip the Open→Draining transition, audit
///     `OFFLINE_DRAIN_STARTED` directly and continue draining.
///   - `None` → no active session for this FN.  HIGH-C5-1 fix
///     (2026-05-21): the W9b walker is now scoped by
///     `offline_session_id`, so absent session means absent cohort
///     by construction; the drain caller treats this as the
///     empty-backlog skip path (`OFFLINE_DRAIN_SKIPPED_EMPTY_BACKLOG`
///     audit with `reason="no_active_offline_session"`), NOT as
///     `BootError::Internal`.  Pre-HIGH-C5-1 the contract was to
///     propagate Internal; the walker scoping fix made the
///     missing-session path safe to skip.
///
/// Distinct name from `current_active_session_id_tx` to avoid
/// silently widening that helper's `OPEN`-only contract for W7
/// callers (operator pin: stage_offline_ack stays strict-OPEN).
///
/// Schema guarantee: partial UNIQUE `ux_offline_active` (W4)
/// ensures at most one session in OPENING/OPEN/DRAINING per FN;
/// this query narrows to OPEN/DRAINING, so at most one row possible.
pub async fn current_open_or_draining_session(
    pool: &SqlitePool,
    fiscal_number: &str,
) -> sqlx::Result<Option<(OfflineSessionId, OfflineSessionState)>> {
    // Decode the TEXT state via the store-side wrapper, then map back to the
    // pure domain enum so the public return type stays unchanged (CS-1b §3).
    let row = sqlx::query_as::<_, (DbOfflineSessionId, DbOfflineSessionState)>(
        "SELECT offline_session_id, state FROM offline_sessions \
         WHERE fiscal_number = ? AND state IN ('OPEN', 'DRAINING') \
         LIMIT 1",
    )
    .bind(fiscal_number)
    .fetch_optional(pool)
    .await?;
    Ok(row.map(|(id, state)| (id.0, state.0)))
}

/// All `fiscal_documents` rows tied to this session that are NOT
/// in a terminal state.
///
/// **Non-terminal set** (9 states, returned):
/// `PREPARED`, `SIGNED`, `ENCRYPTED`, `SENDING`, `SENT`, `KVT1`,
/// `KVT2`, `ERROR_RETRYABLE`, `OFFLINE_LOCAL_ACK`.
///
/// **Terminal set** (excluded): `ACK`, `REJECTED`, `CANCELLED`,
/// `REQUIRES_MANUAL_RECONCILIATION`.
///
/// `OFFLINE_LOCAL_ACK` IS included — it's the durable-local
/// pre-drain state, and the W9 backlog-drain loop needs to see
/// these rows to flip them through the online ladder
/// (`OFFLINE_LOCAL_ACK → SENDING → SENT → KVT1 …`) after
/// return-online.  Operator review pin (PR #54 Round 1 MED-1,
/// 2026-05-15): the SQL is right, the prior docstring was wrong;
/// covered by `list_pending_for_session_includes_offline_local_ack`.
///
/// Ordered by `lnd ASC` so the drain stage can replay in fiscal
/// chain order.  This is the input set for W7's `stage_offline_ack`
/// drain loop and W8's return-online sync.
///
/// Pool-bound (read only).
pub async fn list_pending_for_session(
    pool: &SqlitePool,
    session_id: OfflineSessionId,
) -> sqlx::Result<Vec<DocumentId>> {
    Ok(sqlx::query_scalar::<_, DbDocumentId>(
        "SELECT document_id FROM fiscal_documents \
         WHERE offline_session_id = ? \
           AND state IN ( \
               'PREPARED','SIGNED','ENCRYPTED','SENDING','SENT','KVT1','KVT2', \
               'ERROR_RETRYABLE','OFFLINE_LOCAL_ACK' \
           ) \
         ORDER BY lnd ASC",
    )
    .bind(DbOfflineSessionId(session_id))
    .fetch_all(pool)
    .await?
    .into_iter()
    .map(|w| w.0)
    .collect())
}

// ─── Error classification helpers ─────────────────────────────────────

/// Map sqlx errors from [`insert_opening`] into typed variants.
///
/// Only the `ux_offline_active` partial UNIQUE violation is
/// recognised; everything else propagates as `Database`.  SQLite
/// surfaces partial-UNIQUE violations as
/// `UNIQUE constraint failed: offline_sessions.fiscal_number`
/// (the index column name in the message).  Match on substring;
/// the full message also includes the constraint kind string.
fn classify_insert_opening_error(e: sqlx::Error, fiscal_number: &str) -> OfflineSessionError {
    if let sqlx::Error::Database(ref db_err) = e {
        let msg = db_err.message();
        if msg.contains("UNIQUE constraint failed")
            && msg.contains("offline_sessions.fiscal_number")
        {
            return OfflineSessionError::AnotherSessionActive {
                fiscal_number: fiscal_number.to_string(),
            };
        }
    }
    OfflineSessionError::Database(e)
}

/// Map sqlx errors from [`acquire_code_tx`] into typed variants.
///
/// Two distinct W4 schema features can fire:
///   - trigger `offline_codes_consumed_immutable` → message
///     contains `consumed row is immutable` (RAISE text).
///   - partial UNIQUE `ux_offline_codes_consumed_by_doc` → message
///     contains `UNIQUE constraint failed:
///     offline_codes.consumed_by_document_id`.
fn classify_acquire_error(e: sqlx::Error) -> OfflineSessionError {
    if let sqlx::Error::Database(ref db_err) = e {
        let msg = db_err.message();
        if msg.contains("consumed row is immutable") {
            return OfflineSessionError::OfflineCodeAlreadyConsumed;
        }
        if msg.contains("UNIQUE constraint failed")
            && msg.contains("offline_codes.consumed_by_document_id")
        {
            return OfflineSessionError::OfflineCodeAlreadyConsumed;
        }
    }
    OfflineSessionError::Database(e)
}

// ─── DPS-issued code replenish (migration 028) ────────────────────────────

/// Summary returned by [`insert_dps_codes_tx`] after processing a batch of
/// DPS-issued offline codes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InsertedSummary {
    /// Number of codes actually written to the DB in this call.
    pub inserted: u64,
    /// Number of codes silently skipped because `(fiscal_number, dps_code)`
    /// already existed (partial UNIQUE `ux_offline_codes_fn_dps_code`).
    pub deduped: u64,
}

/// INSERT a batch of DPS-issued offline codes for `fiscal_number`, assigning
/// `code_lnd` values sequentially from `COALESCE(MAX(code_lnd), 0) + 1`.
///
/// ## DPS code semantics
///
/// Each element of `codes` is an opaque ASCII string issued by DPS via the
/// T=112 ASK_OFFLINE_CODES response (live ground truth 2026-07-07:
/// e.g. `"eYme-jhnkWQ"`).  These strings have no natural order; `code_lnd`
/// is the internal FIFO ordinal that governs acquisition sequence via
/// [`acquire_code_tx`].
///
/// ## Dedupe / idempotency (INV-4)
///
/// `INSERT OR IGNORE` against the partial unique index
/// `ux_offline_codes_fn_dps_code ON offline_codes(fiscal_number, dps_code)
/// WHERE dps_code IS NOT NULL` makes a deliberate re-fetch of the same DPS
/// code batch idempotent: a duplicate `(fiscal_number, dps_code)` pair is
/// silently skipped without error.  The returned [`InsertedSummary`]
/// distinguishes inserted-vs-deduped for audit purposes.
///
/// ## code_lnd assignment
///
/// `MAX(code_lnd)` is queried once at the start (inside the caller's
/// `with_immediate` envelope); a local counter advances only when a row is
/// actually inserted.  Deduped paths do NOT consume a `code_lnd` slot.
/// This is race-free: the caller holds the single-writer lease via
/// [`WriteTxConn`] (SQLite WAL RESERVED-lock serialises writers; one
/// `fiscal_number` = one logical writer per frozen invariant #2).
///
/// ## Coexistence with drill codes
///
/// Rows seeded by [`seed_code_range_tx`] carry `dps_code NULL`.  Both kinds
/// share the same `offline_codes` table; the partial UNIQUE index ignores
/// NULL rows (SQLite partial predicate `WHERE dps_code IS NOT NULL`).
/// [`acquire_code_tx`] takes only rows with a `dps_code` ([`USABLE_CODE`]), by
/// `code_lnd ASC`: a drill row is passed over, never consumed and never
/// counted as free ([`usable_codes`]).
///
/// ## Tx-bound discipline (W5 review axis 2)
///
/// Like [`seed_code_range_tx`], all writes to `offline_codes` must run inside
/// a `with_immediate` envelope.  This primitive is intentionally tx-bound;
/// a service-layer ergonomic wrapper is deferred to slice C4.
///
/// No callers beyond tests in this slice (C2).  Wiring to the
/// `ask_offline_codes` response handler is slice C4.
pub async fn insert_dps_codes_tx(
    tx: &mut WriteTxConn<'_>,
    fiscal_number: &str,
    codes: &[String],
) -> sqlx::Result<InsertedSummary> {
    if codes.is_empty() {
        return Ok(InsertedSummary {
            inserted: 0,
            deduped: 0,
        });
    }

    // Compute the starting lnd. Single-writer lease guarantees this MAX is
    // stable for the entire duration of this transaction.
    let max_lnd: i64 = sqlx::query_scalar(
        "SELECT COALESCE(MAX(code_lnd), 0) FROM offline_codes WHERE fiscal_number = ?",
    )
    .bind(fiscal_number)
    .fetch_one(&mut **tx)
    .await?;

    let mut next_lnd = max_lnd + 1;
    let mut inserted = 0u64;
    let mut deduped = 0u64;

    for code in codes {
        let res = sqlx::query(
            "INSERT OR IGNORE INTO offline_codes(fiscal_number, code_lnd, dps_code) \
             VALUES (?, ?, ?)",
        )
        .bind(fiscal_number)
        .bind(next_lnd)
        .bind(code.as_str())
        .execute(&mut **tx)
        .await?;

        if res.rows_affected() == 1 {
            // Row was inserted: advance the lnd counter for the next code.
            next_lnd += 1;
            inserted += 1;
        } else {
            // Row was ignored (dps_code duplicate): the lnd slot is NOT
            // consumed.  next_lnd stays at the same value for the next
            // attempted insert.
            deduped += 1;
        }
    }

    Ok(InsertedSummary { inserted, deduped })
}

/// How many codes the tax service issued to the register are spent here on a document it will
/// never be given (bd `PRRO_GATE-3ckw`).
///
/// The tax service answers a code request with the register's WHOLE stock of codes it has not seen
/// used, topped up to the size asked for. A code on a dead document stays in that stock for ever,
/// comes back in every answer, and brings nothing ([`insert_dps_codes_tx`] skips it: the row is
/// here). It is never given back to the pool either — it is printed on a customer's paper — so a
/// request has to be larger by this many (`OfflineCodeReplenishService::replenish_signed_by`).
///
/// "Dead" is the table at [`fiscal_documents::is_ruled_out`]: never owed, or ruled out. Counting a
/// few too many only asks for a few codes more; missing some is the defect, a pool that shrinks for
/// good. Which way the doubtful ones lean:
///
/// - `REJECTED` without a server number: counted — the tax service refused it, the code is unused
///   there. WITH a server number: not counted — it took the document, and the code with it;
/// - `REQUIRES_MANUAL_RECONCILIATION` nobody has ruled on: NOT counted — the tax service may hold
///   it. The ruling itself makes it countable, so a miss lasts until then;
/// - still to be delivered (`OFFLINE_LOCAL_ACK`, `SENDING` … `KVT2`, `ERROR_RETRYABLE`): NOT
///   counted — delivered, it uses its code up;
/// - `ACK`: not counted — used up. A consumed code that names no document: not counted — nothing
///   says what became of it.
///
/// A register seeded with ordinals only (`dps_code` NULL) has none: the tax service never issued
/// them.
///
/// [`fiscal_documents::is_ruled_out`]: crate::db::repositories::fiscal_documents::is_ruled_out
pub async fn codes_spent_never_delivered(
    pool: &SqlitePool,
    fiscal_number: &str,
) -> sqlx::Result<i64> {
    sqlx::query_scalar(&format!(
        "SELECT COUNT(*) FROM offline_codes \
         WHERE fiscal_number = ? AND dps_code IS NOT NULL \
           AND consumed_by_document_id IN ( \
               SELECT document_id FROM fiscal_documents \
               WHERE fiscal_number = ? AND ({NEVER_OWED_SQL} OR {RULED_OUT_SQL}))"
    ))
    .bind(fiscal_number)
    .bind(fiscal_number)
    .fetch_one(pool)
    .await
}
