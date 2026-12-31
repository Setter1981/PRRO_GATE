//! Repository for `ingress_inbox`.
//!
//! Implements spec §6.2 / decision #31 — the most subtle correctness gate
//! in M1: idempotent ingress with three distinct outcomes.
//!
//! Behaviour of `insert(NewInboxEntry)`:
//! - **Created** — first time `(fiscal_number, idempotency_key)` is seen;
//!   the row is persisted with `status='NEW'` and the populated row is
//!   returned.
//! - **Replay** — the same `(fn, idem_key)` is already on file AND the
//!   submitted `payload_sha256_canonical` matches the stored one; the
//!   existing row is returned.  Caller MUST treat this as success
//!   (idempotent retry of the same logical request) and MUST NOT
//!   re-process.
//! - **Conflict** — same `(fn, idem_key)` but a different payload hash;
//!   returns both hashes so the caller can audit the discrepancy.
//!   This is NEVER a silent replay — the gateway refuses to reuse an
//!   idempotency key for a different payload.
//!
//! All branches run inside a single `db::tx::with_immediate` transaction
//! so the probe-then-insert is atomic against concurrent ingress
//! attempts on the same key.  This is the canonical use-site for the
//! `with_immediate` primitive in M1.

use crate::db::models::enums::Protocol;
use crate::db::models::ids::DocumentId;
use crate::db::tx::{with_immediate, WriteTxConn};
use crate::db::types::{DbDocumentId, DbProtocol};
use sqlx::{Row, SqliteConnection, SqlitePool};

#[derive(Debug, Clone)]
pub struct InboxRow {
    pub request_id: [u8; 16],
    pub fiscal_number: String,
    pub protocol: Protocol,
    pub operation_type: String,
    pub idempotency_key: String,
    pub status: String,
    pub payload_json: String,
    pub payload_sha256_canonical: [u8; 32],
    pub correlation_id: Option<String>,
    pub received_at: String,
    /// RS-2 A-H1 — recovery identity (migration 021).  The persisted row
    /// is the ONLY input the write-path SEAM (and a crash-recovery reaper)
    /// gets, so it carries the fiscal cashier attribution + the
    /// listener-stamped `driver_id` that drives tax-group translation.
    /// `signed_by_cashier_id` is legitimately `None` (no cashier on the
    /// command); `driver_id` is `None` only for pre-021 legacy rows — RS-3
    /// MUST fail closed on a missing `driver_id` for a row it processes.
    pub signed_by_cashier_id: Option<String>,
    pub driver_id: Option<String>,
    /// RS-2 A-H1 follow-up (migration 022).  The receipt/document timestamp
    /// (`Utc::now()` at ingest) + the wire's declared total — the two further
    /// `CanonicalFiscalCommand` fields the write-path consumes (DPS TS + the
    /// stage_sign sum cross-check).  These columns are NULLABLE for storage
    /// (additive migration), but RS-3 has a stricter PROCESSING contract —
    /// `business_ts` required for every row, `total_sum_kop` required for
    /// SELL/RETURN, rejected/audited before `stage_acquire`; see the
    /// null-handling contract in [`crate::runtime::ingress::seam`].
    /// `business_ts` is `None` only for pre-022 legacy rows; `total_sum_kop`
    /// is `None` for SHIFT_OPEN / Z (no total).
    pub business_ts: Option<String>,
    pub total_sum_kop: Option<i64>,
}

#[derive(Debug, Clone)]
pub struct NewInboxEntry {
    pub request_id: [u8; 16],
    pub fiscal_number: String,
    pub protocol: Protocol,
    pub operation_type: String,
    pub idempotency_key: String,
    pub payload_json: String,
    pub payload_sha256_canonical: [u8; 32],
    pub correlation_id: Option<String>,
    /// RS-2 A-H1 — see [`InboxRow::driver_id`] / [`InboxRow::signed_by_cashier_id`].
    /// The handler populates `driver_id` from the listener-stamped config
    /// and `signed_by_cashier_id` from the VALIDATED command.
    pub signed_by_cashier_id: Option<String>,
    pub driver_id: Option<String>,
    /// RS-2 A-H1 follow-up (migration 022) — see [`InboxRow::business_ts`] /
    /// [`InboxRow::total_sum_kop`].  The handler populates `business_ts` for
    /// every new row; `total_sum_kop` from the validated command (SELL/RETURN).
    pub business_ts: Option<String>,
    pub total_sum_kop: Option<i64>,
}

#[derive(Debug, Clone)]
pub enum InboxInsertOutcome {
    Created(InboxRow),
    Replay(InboxRow),
    Conflict {
        /// The PERSISTED row's `request_id` (the original submission's id).
        /// The conflict response references THIS id (not the rejected
        /// submission's freshly-minted one), and the audit records both
        /// identities + both hashes (RS-2 piece-4b/5a).
        existing_request_id: [u8; 16],
        existing_payload_hash: [u8; 32],
        submitted_payload_hash: [u8; 32],
    },
}

/// RS-2 piece-5a — release a NOT-yet-durable inbox row after a seam
/// fiscalization FAILURE (currently only `FiscalError::NotImplemented`,
/// pre-RS-3).  **GUARDED `WHERE status = 'NEW'`:** it can NEVER delete a
/// `PROCESSING` / `DONE` / terminal row — a future RS-3 error that fires
/// AFTER the row advances must NOT reach this and must NOT remove a
/// durable row.  Releasing the NEW gate lets a retry of a failed-pre-
/// durable request re-attempt (`Created → seam` again) deterministically
/// instead of becoming a stuck `IN_PROGRESS` replay.  Returns the rows
/// deleted (0 if the row already advanced — benign).
pub async fn delete_new_by_request_id(
    pool: &SqlitePool,
    request_id: &[u8; 16],
) -> sqlx::Result<u64> {
    let res = sqlx::query("DELETE FROM ingress_inbox WHERE request_id = ? AND status = 'NEW'")
        .bind(&request_id[..])
        .execute(pool)
        .await?;
    Ok(res.rows_affected())
}

/// Record the cashier filled in for a request that named nobody
/// (`services::write_path::inline::with_its_cashier`). **GUARDED** twice: only a row still `NEW`
/// (nothing has been made of it), and only one that names nobody — a named cashier is never
/// replaced. One autocommit statement, under the caller's per-register write lease.
pub async fn name_the_cashier_of_new(
    pool: &SqlitePool,
    request_id: &[u8; 16],
    cashier: &str,
) -> sqlx::Result<()> {
    sqlx::query(
        "UPDATE ingress_inbox SET signed_by_cashier_id = ? \
         WHERE request_id = ? AND status = 'NEW' AND signed_by_cashier_id IS NULL",
    )
    .bind(cashier)
    .bind(&request_id[..])
    .execute(pool)
    .await?;
    Ok(())
}

/// The tx-bound twin of [`delete_new_by_request_id`], for the release of a refused request's
/// row recorded in the SAME transaction as its audit row
/// (`services::write_path::inline::release_refused_request`, PRRO_GATE-91d). **GUARDED
/// `WHERE status = 'NEW'`:** a `PROCESSING` / `DONE` / `REJECTED` row is never deleted — the
/// lease (`NEW → PROCESSING`) is taken in the transaction that mints the document, so only a
/// request that minted nothing can match. Returns whether a row was deleted.
pub async fn delete_new_tx(tx: &mut WriteTxConn<'_>, request_id: &[u8; 16]) -> sqlx::Result<bool> {
    let res = sqlx::query("DELETE FROM ingress_inbox WHERE request_id = ? AND status = 'NEW'")
        .bind(&request_id[..])
        .execute(&mut **tx)
        .await?;
    Ok(res.rows_affected() == 1)
}

/// Delete the row of a request refused in the SAME transaction that leased it
/// ([`acquire_lease`], `NEW → PROCESSING`): a refusal "try again later" that minted nothing
/// (`services::write_path::refused_key`). **GUARDED** twice: `status = 'PROCESSING'` (never a
/// finished row), and no document stands under the request id — a request that ever minted one,
/// whatever became of it, keeps its row and is answered from the ledger. Returns the deleted
/// row's `(fiscal_number, operation_type)`; `None` — nothing deleted.
pub async fn delete_leased_without_document_tx(
    tx: &mut WriteTxConn<'_>,
    request_id: &[u8; 16],
) -> sqlx::Result<Option<(String, String)>> {
    sqlx::query_as(
        "DELETE FROM ingress_inbox \
         WHERE request_id = ? AND status = 'PROCESSING' \
           AND NOT EXISTS (SELECT 1 FROM fiscal_documents \
                           WHERE fiscal_documents.request_id = ingress_inbox.request_id) \
         RETURNING fiscal_number, operation_type",
    )
    .bind(&request_id[..])
    .fetch_optional(&mut **tx)
    .await
}

pub async fn insert(pool: &SqlitePool, n: &NewInboxEntry) -> anyhow::Result<InboxInsertOutcome> {
    let n = n.clone();
    with_immediate(pool, move |conn| {
        Box::pin(async move { insert_tx(conn, &n).await })
    })
    .await
}

/// [`insert`] inside the caller's transaction (the gateway's own requests:
/// `services::write_path::internal_attempts`, which decides on the attempt it inserts in the
/// same transaction).
pub async fn insert_tx(
    conn: &mut WriteTxConn<'_>,
    n: &NewInboxEntry,
) -> anyhow::Result<InboxInsertOutcome> {
    // Step 1: probe by (fn, idem_key) inside the RESERVED-locked tx.
    let existing = sqlx::query!(
        r#"SELECT request_id      as "request_id: Vec<u8>",
                          fiscal_number,
                          protocol         as "protocol: DbProtocol",
                          operation_type,
                          idempotency_key,
                          status,
                          payload_json,
                          payload_sha256_canonical as "payload_sha256_canonical: Vec<u8>",
                          correlation_id,
                          received_at,
                          signed_by_cashier_id,
                          driver_id,
                          business_ts,
                          total_sum_kop
                   FROM ingress_inbox
                   WHERE fiscal_number = ? AND idempotency_key = ?"#,
        n.fiscal_number,
        n.idempotency_key
    )
    .fetch_optional(&mut **conn)
    .await?;

    if let Some(r) = existing {
        let existing_hash: [u8; 32] = r
            .payload_sha256_canonical
            .as_slice()
            .try_into()
            .map_err(|_| anyhow::anyhow!("bad sha256 length in inbox row"))?;
        let request_id: [u8; 16] = r
            .request_id
            .as_slice()
            .try_into()
            .map_err(|_| anyhow::anyhow!("bad request_id length in inbox row"))?;
        if existing_hash == n.payload_sha256_canonical {
            return Ok(InboxInsertOutcome::Replay(InboxRow {
                request_id,
                fiscal_number: r.fiscal_number,
                protocol: r.protocol.0,
                operation_type: r.operation_type,
                idempotency_key: r.idempotency_key,
                status: r.status,
                payload_json: r.payload_json,
                payload_sha256_canonical: existing_hash,
                correlation_id: r.correlation_id,
                received_at: r.received_at,
                signed_by_cashier_id: r.signed_by_cashier_id,
                driver_id: r.driver_id,
                business_ts: r.business_ts,
                total_sum_kop: r.total_sum_kop,
            }));
        } else {
            return Ok(InboxInsertOutcome::Conflict {
                existing_request_id: request_id,
                existing_payload_hash: existing_hash,
                submitted_payload_hash: n.payload_sha256_canonical,
            });
        }
    }

    // Step 2: no existing row — insert.
    sqlx::query(
        "INSERT INTO ingress_inbox (
                     request_id, fiscal_number, protocol, operation_type,
                     idempotency_key, payload_json, payload_sha256_canonical, correlation_id,
                     signed_by_cashier_id, driver_id, business_ts, total_sum_kop
                 ) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
    )
    .bind(&n.request_id[..])
    .bind(&n.fiscal_number)
    .bind(n.protocol.as_str())
    .bind(&n.operation_type)
    .bind(&n.idempotency_key)
    .bind(&n.payload_json)
    .bind(&n.payload_sha256_canonical[..])
    .bind(n.correlation_id.as_deref())
    .bind(n.signed_by_cashier_id.as_deref())
    .bind(n.driver_id.as_deref())
    .bind(n.business_ts.as_deref())
    .bind(n.total_sum_kop)
    .execute(&mut **conn)
    .await?;

    // Read back received_at (server-side default) so the caller sees
    // the canonical row as persisted.
    let received_at: String = sqlx::query_scalar(
        "SELECT received_at FROM ingress_inbox WHERE fiscal_number = ? AND idempotency_key = ?",
    )
    .bind(&n.fiscal_number)
    .bind(&n.idempotency_key)
    .fetch_one(&mut **conn)
    .await?;

    Ok(InboxInsertOutcome::Created(InboxRow {
        request_id: n.request_id,
        fiscal_number: n.fiscal_number.clone(),
        protocol: n.protocol,
        operation_type: n.operation_type.clone(),
        idempotency_key: n.idempotency_key.clone(),
        status: "NEW".to_string(),
        payload_json: n.payload_json.clone(),
        payload_sha256_canonical: n.payload_sha256_canonical,
        correlation_id: n.correlation_id.clone(),
        received_at,
        signed_by_cashier_id: n.signed_by_cashier_id.clone(),
        driver_id: n.driver_id.clone(),
        business_ts: n.business_ts.clone(),
        total_sum_kop: n.total_sum_kop,
    }))
}

/// W4-Z2a piece 6b.3 — pre-tx fiscal_number lookup.  Read-only;
/// no lease, no CAS.  Used by `stage_acquire` to hoist `pool_secure`
/// tax_snapshot loading OUT of the main-pool `with_immediate`
/// envelope (per INV-1 — minimise non-essential work inside the
/// write tx).
///
/// Returns `Some(fn)` if a `status = 'NEW'` row exists for
/// `request_id`, `None` otherwise.  A `Some` result is advisory only:
/// by the time the caller opens `with_immediate` and calls
/// [`acquire_lease`], another worker may have taken the row (CAS
/// returns `None` → `Noop`).  Callers MUST assert
/// `inbox.fiscal_number == peeked_fn` inside the tx — unreachable
/// under inbox primary-key invariant, fails loud on regression.
///
/// Filter `status = 'NEW'` avoids loading the secure-pool snapshot
/// for rows another worker has already leased.
pub async fn peek_fiscal_number_by_request_id(
    pool: &SqlitePool,
    request_id: &[u8; 16],
) -> sqlx::Result<Option<String>> {
    let req_slice: &[u8] = request_id;
    let row = sqlx::query!(
        r#"SELECT fiscal_number
           FROM ingress_inbox
           WHERE request_id = ? AND status = 'NEW'"#,
        req_slice
    )
    .fetch_optional(pool)
    .await?;
    Ok(row.map(|r| r.fiscal_number))
}

/// Is a request already recorded under `(fiscal_number, idempotency_key)`, in any state?
/// Read-only, no lease. The ingress's guards that read state which changes (the drawer, the
/// shift, the settings) stand aside for such a request — one rule,
/// `runtime::ingress::convert::refuse_unless_recorded`: it was judged when it was first converted,
/// and [`insert`] answers its retry (replay / conflict).
pub async fn is_recorded(
    pool: &SqlitePool,
    fiscal_number: &str,
    idempotency_key: &str,
) -> sqlx::Result<bool> {
    let n: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM ingress_inbox WHERE fiscal_number = ? AND idempotency_key = ?",
    )
    .bind(fiscal_number)
    .bind(idempotency_key)
    .fetch_one(pool)
    .await?;
    Ok(n > 0)
}

/// The row recorded under `(fiscal_number, idempotency_key)`, in any state; `None` — the
/// register holds no request under this key. The key is scoped by the register, not by the
/// source (`ux_inbox_fn_idem`). Read-only, on the pool: no transaction, no lease — the lookup of
/// `GET /v1/request/:fn` (`runtime::ingress::server`), which hands the row to the same resolver a
/// repeat found by [`insert`] goes to. A row that cannot be read is an error, never `None`.
pub async fn find_by_key(
    pool: &SqlitePool,
    fiscal_number: &str,
    idempotency_key: &str,
) -> sqlx::Result<Option<InboxRow>> {
    let Some(r) = sqlx::query(
        "SELECT request_id, fiscal_number, protocol, operation_type, idempotency_key, status, \
                payload_json, payload_sha256_canonical, correlation_id, received_at, \
                signed_by_cashier_id, driver_id, business_ts, total_sum_kop \
         FROM ingress_inbox WHERE fiscal_number = ? AND idempotency_key = ?",
    )
    .bind(fiscal_number)
    .bind(idempotency_key)
    .fetch_optional(pool)
    .await?
    else {
        return Ok(None);
    };
    let request_id: Vec<u8> = r.try_get("request_id")?;
    let payload_sha256: Vec<u8> = r.try_get("payload_sha256_canonical")?;
    Ok(Some(InboxRow {
        request_id: request_id
            .try_into()
            .map_err(|_| sqlx::Error::Decode("inbox.request_id length != 16".into()))?,
        fiscal_number: r.try_get("fiscal_number")?,
        protocol: r.try_get::<DbProtocol, _>("protocol")?.0,
        operation_type: r.try_get("operation_type")?,
        idempotency_key: r.try_get("idempotency_key")?,
        status: r.try_get("status")?,
        payload_json: r.try_get("payload_json")?,
        payload_sha256_canonical: payload_sha256.try_into().map_err(|_| {
            sqlx::Error::Decode("inbox.payload_sha256_canonical length != 32".into())
        })?,
        correlation_id: r.try_get("correlation_id")?,
        received_at: r.try_get("received_at")?,
        signed_by_cashier_id: r.try_get("signed_by_cashier_id")?,
        driver_id: r.try_get("driver_id")?,
        business_ts: r.try_get("business_ts")?,
        total_sum_kop: r.try_get("total_sum_kop")?,
    }))
}

/// W5 / W0-1 §3.1 stage 1 — atomically claim an inbox row for
/// processing.  CAS `status = 'NEW' → 'PROCESSING'` keyed on
/// `request_id`.  Returns:
///   - `Some(row)` — lease acquired; row state was `NEW`, now
///     `PROCESSING`.
///   - `None` — lease miss; row was already `PROCESSING` /
///     `DONE` / `REJECTED` / `ERROR` (another worker has it,
///     or processing is complete).  Caller maps to
///     `WorkerProcessResult::Noop`.
///
/// Orthogonal to `insert`: this method takes an existing row and
/// flips its status atomically inside the worker's
/// `with_immediate` envelope.  Replay / conflict detection at
/// ingress time is handled by `insert` against UNIQUE
/// `(fiscal_number, idempotency_key)` and is NOT involved here.
pub async fn acquire_lease(
    tx: &mut WriteTxConn<'_>,
    request_id: &[u8; 16],
) -> sqlx::Result<Option<InboxRow>> {
    let req_slice: &[u8] = request_id;
    let row = sqlx::query!(
        r#"UPDATE ingress_inbox
           SET status = 'PROCESSING', processed_at = CURRENT_TIMESTAMP
           WHERE request_id = ? AND status = 'NEW'
           RETURNING request_id      as "request_id: Vec<u8>",
                     fiscal_number,
                     protocol         as "protocol: DbProtocol",
                     operation_type,
                     idempotency_key,
                     status,
                     payload_json,
                     payload_sha256_canonical as "payload_sha256_canonical: Vec<u8>",
                     correlation_id,
                     received_at,
                     signed_by_cashier_id,
                     driver_id,
                     business_ts,
                     total_sum_kop"#,
        req_slice
    )
    .fetch_optional(&mut **tx)
    .await?;
    let Some(r) = row else { return Ok(None) };
    let req_array: [u8; 16] = r
        .request_id
        .as_slice()
        .try_into()
        .map_err(|_| sqlx::Error::Decode("inbox.request_id length != 16".into()))?;
    let sha_array: [u8; 32] = r
        .payload_sha256_canonical
        .as_slice()
        .try_into()
        .map_err(|_| sqlx::Error::Decode("inbox.payload_sha256_canonical length != 32".into()))?;
    Ok(Some(InboxRow {
        request_id: req_array,
        fiscal_number: r.fiscal_number,
        protocol: r.protocol.0,
        operation_type: r.operation_type,
        idempotency_key: r.idempotency_key,
        status: r.status,
        payload_json: r.payload_json,
        payload_sha256_canonical: sha_array,
        correlation_id: r.correlation_id,
        received_at: r.received_at,
        signed_by_cashier_id: r.signed_by_cashier_id,
        driver_id: r.driver_id,
        business_ts: r.business_ts,
        total_sum_kop: r.total_sum_kop,
    }))
}

/// W5 stage 1 reject path — finalise an inbox row to terminal
/// `REJECTED` status without going through `transition_state`.
/// Used when a guard fails (NodeMode != Online, shift state
/// mismatch, missing profile binding, invalid payload).  No
/// `fiscal_documents` row is created and no `lnd` is allocated;
/// the inbox row carries the rejection.
///
/// **CALLER OBLIGATION**: this SQL has NO source-state guard.
/// It rewrites ANY status by `request_id`.  Safe ONLY when the
/// caller has just CAS'd `acquire_lease` to `PROCESSING` within
/// the same `with_immediate` envelope — that guarantees status
/// was `NEW` immediately before this call.  Pre-lease callers
/// (e.g., `stage_acquire` snapshot-reload reject path) MUST use
/// the guarded variant [`mark_rejected_if_new_tx`].
pub async fn mark_rejected_tx(tx: &mut WriteTxConn<'_>, request_id: &[u8; 16]) -> sqlx::Result<()> {
    let req_slice: &[u8] = request_id;
    sqlx::query(
        "UPDATE ingress_inbox \
         SET status = 'REJECTED', processed_at = CURRENT_TIMESTAMP \
         WHERE request_id = ?",
    )
    .bind(req_slice)
    .execute(&mut **tx)
    .await?;
    Ok(())
}

/// W4-Z2a piece 16 (review round 3 R1 H1 close) — pre-lease
/// reject variant with source-state guard.  Only flips
/// `status = NEW → REJECTED`.  Returns `true` if the row was
/// `NEW` and got marked, `false` otherwise (already
/// `PROCESSING` / `DONE` / `REJECTED` / `ERROR` — race lost
/// to another worker OR already terminal).
///
/// **Use**: pre-lease reject paths (`stage_acquire` snapshot
/// reload failure pattern) where no `acquire_lease` was
/// performed and the caller cannot assume current status.
/// Race-safe: if another worker took the lease between the
/// pool-bound peek and this small reject tx, the UPDATE
/// affects zero rows and the existing PROCESSING lease is
/// untouched.  Caller treats `false` as race-lost → return
/// `Noop` semantically equivalent to lease-miss.
pub async fn mark_rejected_if_new_tx(
    tx: &mut WriteTxConn<'_>,
    request_id: &[u8; 16],
) -> sqlx::Result<bool> {
    let req_slice: &[u8] = request_id;
    let res = sqlx::query(
        "UPDATE ingress_inbox \
         SET status = 'REJECTED', processed_at = CURRENT_TIMESTAMP \
         WHERE request_id = ? AND status = 'NEW'",
    )
    .bind(req_slice)
    .execute(&mut **tx)
    .await?;
    Ok(res.rows_affected() == 1)
}

/// RS-3 A1 — source-state-guarded reject for the POST-lease terminalize
/// path ([`crate::runtime::ingress::canonical_builder::terminalize_rejected_tx`]).
/// Only flips `status = PROCESSING → REJECTED`; returns `true` iff a
/// PROCESSING row was marked.
///
/// `false` means the row was NOT in PROCESSING — a double-drive, a stale /
/// wrong `request_id`, or a concurrently-completed row. The caller MUST
/// treat `false` as an error so a terminal `DONE` row is never clobbered to
/// `REJECTED` (which would silently disagree with its issued
/// `fiscal_documents` ledger row). Use this for the build-reject path that
/// runs AFTER `acquire_lease`; the unguarded [`mark_rejected_tx`] is for the
/// proven-just-leased same-tx callsite only.
pub async fn mark_rejected_if_processing_tx(
    tx: &mut WriteTxConn<'_>,
    request_id: &[u8; 16],
) -> sqlx::Result<bool> {
    let req_slice: &[u8] = request_id;
    let res = sqlx::query(
        "UPDATE ingress_inbox \
         SET status = 'REJECTED', processed_at = CURRENT_TIMESTAMP \
         WHERE request_id = ? AND status = 'PROCESSING'",
    )
    .bind(req_slice)
    .execute(&mut **tx)
    .await?;
    Ok(res.rows_affected() == 1)
}

/// W8 stage 5 finalize — finalise the inbox row to terminal `DONE`
/// status **inside** the same `with_immediate` envelope as the CAS
/// `Kvt2 → Ack` on `fiscal_documents`.  Tx-bound; mirror of
/// [`mark_rejected_tx`] but with `status = 'DONE'`.
///
/// **Source-state guard (W8 review F4 close).**  The `WHERE` clause
/// requires `status = 'PROCESSING'`.  Without this guard, a
/// caller-bug-induced wrong `request_id` could silently rewrite a
/// terminal `DONE` / `REJECTED` / `ERROR` inbox row and
/// `processed_at`.  After the W8.3 source-of-truth refactor,
/// `request_id` comes from the doc row (not from caller params),
/// so this guard becomes belt-and-braces — but it also closes a
/// forensic-audit class of bug for repeat callers.  Repeat-on-Ack
/// does not reach here because the upstream CAS `Kvt2 → Ack`
/// short-circuits to `AlreadyAcked` first.
///
/// **Atomicity contract.**  Caller (`stage_finalize::run`) MUST
/// invoke this after the CAS Applied AND the seed advance AND
/// before / alongside the outbox INSERT + audit row.  All five
/// writes commit atomically; partial commits are impossible by
/// construction.
///
/// Returns `true` if the inbox row existed in `PROCESSING` and was
/// advanced to `DONE`; `false` indicates either a missing
/// `request_id` OR a non-`PROCESSING` source state — both are
/// state-invariant breaches from the finalize standpoint.  Caller
/// MUST treat `false` as a typed stage error
/// (`StageFinalizeError::InboxDoneMissing`), not silent ignore.
pub async fn mark_done_tx(tx: &mut WriteTxConn<'_>, request_id: &[u8; 16]) -> sqlx::Result<bool> {
    let req_slice: &[u8] = request_id;
    let res = sqlx::query(
        "UPDATE ingress_inbox \
         SET status = 'DONE', processed_at = CURRENT_TIMESTAMP \
         WHERE request_id = ? AND status = 'PROCESSING'",
    )
    .bind(req_slice)
    .execute(&mut **tx)
    .await?;
    Ok(res.rows_affected() == 1)
}

/// The request row of a document in manual reconciliation, as the recheck of that document needs it
/// ([`recheck_request`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RecheckRequest {
    /// `REJECTED` by the inbox reaper, for the document in manual reconciliation: to be reopened
    /// ([`reopen_reaped_request_tx`]), or `stage_finalize` could never complete the document.
    Reaped { request_id: [u8; 16] },
    /// Nothing to do: `stage_finalize` completes the document with the row as it is.
    LeftAsItIs,
    /// Any other row: the recheck is refused. `status` is the row's.
    NotReopenable { status: String },
}

/// What the recheck of `document_id` must do with its request row. Reads only.
///
/// - `PROCESSING` — nothing: the reaper leaves the request of a document nobody ruled on open;
/// - `REJECTED` — to be reopened, only when the REAPER closed it for a document in manual
///   reconciliation, as it did before it knew an undecided document from a failed one. The row
///   itself holds no reason (`error_text` is written by nobody); the reaper's audit row, written in
///   the transaction that closes it (`INBOX_REAPER_FAILED_DOC_TERMINALISED` with the document's
///   state), is what is asked;
/// - `DONE` of a document issued OFFLINE — nothing: the reaper closed it when the receipt was issued
///   (`OFFLINE_LOCAL_ACK`), and `stage_finalize` accepts exactly that row; of any other document —
///   refused;
/// - `NEW`, `ERROR` — refused;
/// - no row at all — nothing. No product path makes such a document: the gateway's own ones (an
///   offline session's BEGIN and END, an automatic Z) have a request row too.
pub async fn recheck_request(
    conn: &mut SqliteConnection,
    document_id: DocumentId,
) -> sqlx::Result<RecheckRequest> {
    let row: Option<(Vec<u8>, String, bool, bool)> = sqlx::query_as(
        "SELECT i.request_id, i.status, fd.offline_fiscal_no IS NOT NULL, \
                EXISTS (SELECT 1 FROM audit_log a \
                         WHERE a.entity_type = 'ingress_inbox' \
                           AND a.entity_id = lower(hex(i.request_id)) \
                           AND a.event_type = 'INBOX_REAPER_FAILED_DOC_TERMINALISED' \
                           AND json_extract(a.event_payload_json, '$.doc_state') \
                               = 'REQUIRES_MANUAL_RECONCILIATION') \
         FROM fiscal_documents fd JOIN ingress_inbox i ON i.request_id = fd.request_id \
         WHERE fd.document_id = ?",
    )
    .bind(DbDocumentId(document_id))
    .fetch_optional(&mut *conn)
    .await?;
    let Some((request_id, status, issued_offline, by_the_reaper)) = row else {
        return Ok(RecheckRequest::LeftAsItIs);
    };
    Ok(match status.as_str() {
        "PROCESSING" => RecheckRequest::LeftAsItIs,
        "DONE" if issued_offline => RecheckRequest::LeftAsItIs,
        "REJECTED" if by_the_reaper => RecheckRequest::Reaped {
            request_id: request_id
                .try_into()
                .map_err(|_| sqlx::Error::Decode("request_id is not 16 bytes".into()))?,
        },
        _ => RecheckRequest::NotReopenable { status },
    })
}

/// Reopen the request the inbox reaper closed for `document_id`: `REJECTED` → `PROCESSING`, as the
/// row was when the `SENT` probe sent the document to manual reconciliation. The ONE place where a
/// closed request is reopened; its one caller (pinned by `tests/s7_p2_2_sole_seam.rs`) is
/// `services::reconciliation::document_recheck`, in the transaction that moves the document back to
/// `SENT`.
///
/// Guarded on the state and the document's id; WHO closed the row is the caller's check
/// ([`recheck_request`]). `processed_at` is now: the reaper's age gate starts again. Should the
/// document return to manual reconciliation, the row stays open until a person rules on it.
/// Returns `true` — exactly this row was reopened; `false` — nothing was written.
pub async fn reopen_reaped_request_tx(
    tx: &mut WriteTxConn<'_>,
    document_id: DocumentId,
) -> sqlx::Result<bool> {
    let res = sqlx::query(
        "UPDATE ingress_inbox \
         SET status = 'PROCESSING', processed_at = CURRENT_TIMESTAMP \
         WHERE status = 'REJECTED' \
           AND request_id = (SELECT request_id FROM fiscal_documents WHERE document_id = ?)",
    )
    .bind(DbDocumentId(document_id))
    .execute(&mut **tx)
    .await?;
    Ok(res.rows_affected() == 1)
}

/// Whether the inbox row of `request_id` exists AND rests in `DONE`.
///
/// Read-only, tx-bound (the same envelope as the finalize CAS that asks).
/// Used ONLY by `stage_finalize::run` after a `false` from [`mark_done_tx`],
/// to tell the one legitimate non-`PROCESSING` source state of an
/// offline-origin document (the inbox reaper already converged its row to
/// `DONE` while the doc rested `OFFLINE_LOCAL_ACK`) from a truly missing row.
pub async fn is_done_tx(tx: &mut WriteTxConn<'_>, request_id: &[u8; 16]) -> sqlx::Result<bool> {
    let req_slice: &[u8] = request_id;
    let done: Option<i64> = sqlx::query_scalar(
        "SELECT 1 FROM ingress_inbox WHERE request_id = ? AND status = 'DONE' LIMIT 1",
    )
    .bind(req_slice)
    .fetch_optional(&mut **tx)
    .await?;
    Ok(done.is_some())
}
