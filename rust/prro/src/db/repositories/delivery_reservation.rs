//! Repository for `delivery_reservation` (CS-2, Spec #4 part A §3).
//!
//! Schema: `rust/prro/migrations/032_delivery_reservation.sql` — the
//! durable certainty / fence authority for the Sending / CallStarted
//! window (Spec #4 §1).  The table owns the call lifecycle
//! `ReservedNotStarted → CallStarted → OutcomeObserved` and delivery
//! certainty via the three orthogonal Spec #2 §2 fields.
//!
//! **LIVE since the S7-1 cutover (#336).**  The write path authorizes and
//! records through this repo (`stage_send.rs:1873`/`:1188`), boot resolves
//! its residue (`reservation_boot_pass.rs`), and the fence guards every
//! foreign writer.  The only
//! consumers in CS-2 are the migration / persistence regression tests
//! (`tests/migration_032_delivery_reservation.rs`).  The static
//! call-graph pin (merge pin §6.4) asserts exactly that.
//!
//! Repo policy (mirrors `outbox.rs`):
//! - runtime-bound `sqlx::query` / `query_as` (NOT the compile-checked
//!   `query!`) so the `.sqlx` dual-cache is untouched.
//! - errors bubble up unmodified; PK / UNIQUE / CHECK / trigger `ABORT`
//!   violations surface as `sqlx::Error` for the caller to route.
//! - `insert` is **tx-only** (`&mut WriteTxConn`): the
//!   `attempt_no = MAX(attempt_no) + 1` read and the INSERT must live in
//!   the same `BEGIN IMMEDIATE` envelope so the per-document attempt
//!   counter is race-free.  The `UNIQUE (document_id, attempt_no)`
//!   constraint is the backstop.
//! - `get_active_for_fn` is pool-bound (read-only fence lookup).

use crate::db::models::enums::DocState;
use crate::db::models::ids::DocumentId;
use crate::db::tx::WriteTxConn;
use crate::db::types::DbDocumentId;
use prro_domain::delivery::evidence::EvidenceDiscriminant;
use prro_domain::delivery::{
    NodeEffect, ObservedOutcomeV1, SubmissionCertainty, SubmissionEvidence,
};

/// Fresh 16-byte reservation identity.  Minimal by design (a CS-2 decision
/// kept since): a bare `[u8; 16]` rather than a domain newtype, mirroring
/// the raw-blob binding style `outbox.rs` uses for `payload_sha256`.
/// CS-3 promotes this to a typed id if the activation contract needs it.
pub type ReservationId = [u8; 16];

/// Inputs for [`insert`].  The caller supplies the identity + immutable
/// protocol binding; `attempt_no` is computed inside the tx (NOT passed);
/// `state` starts at `RESERVED_NOT_STARTED` (schema DEFAULT + the
/// `insert_state` trigger enforce it); `created_at` / `updated_at` are
/// DB-clock DEFAULTs; the outcome fields (`submission_certainty`,
/// `response_provenance`, `routing_class`, `remote_correlation_id`) and
/// `call_started_at` are all NULL at creation per the structural matrix.
#[derive(Clone, Debug)]
pub struct NewReservation {
    pub reservation_id: ReservationId,
    pub document_id: DocumentId,
    pub fiscal_number: String,
    /// `'FSCO_ZZD'` | `'EVPZ_DPS'` — the immutable bound protocol (A4-4).
    pub dps_protocol_id: String,
    pub protocol_contract_version: i64,
    /// NULL unless a capability profile is pinned; `>= 1` when present.
    pub capability_profile_version: Option<i64>,
    /// NULL unless an endpoint config revision is pinned; `>= 1` when present.
    pub endpoint_config_revision: Option<i64>,
    /// 32-byte protocol-specific envelope hash (`length = 32` CHECK).
    pub envelope_hash: [u8; 32],
}

/// Insert a fresh reservation as `RESERVED_NOT_STARTED`.
///
/// **Atomicity contract.**  `attempt_no` is derived as
/// `COALESCE(MAX(attempt_no), 0) + 1` over the rows for `document_id`,
/// read and written inside the SAME `with_immediate` `BEGIN IMMEDIATE`
/// envelope the caller opened (`&mut WriteTxConn`).  The
/// `UNIQUE (document_id, attempt_no)` index is the backstop against a
/// racing writer; the `no_replace` collision-guard trigger additionally
/// blocks any `INSERT OR REPLACE`-style eviction of the same
/// `reservation_id` / `(document_id, attempt_no)` / active-FN fence.
///
/// Returns the assigned `attempt_no`.  The row is created with the
/// outcome fields NULL and no `call_started_at` (the `insert_state`
/// trigger and the RESERVED_NOT_STARTED structural CHECK enforce it).
///
/// Production caller: `authorize_submission` (the sole minting path); also persistence tests.
pub async fn insert(tx: &mut WriteTxConn<'_>, row: NewReservation) -> sqlx::Result<i64> {
    // Next attempt for this document, monotonic from 1.  Append-only:
    // the delete trigger forbids row removal, so MAX never regresses.
    let next_attempt: i64 = sqlx::query_scalar(
        "SELECT COALESCE(MAX(attempt_no), 0) + 1 FROM delivery_reservation \
         WHERE document_id = ?",
    )
    .bind(DbDocumentId(row.document_id))
    .fetch_one(&mut **tx)
    .await?;

    sqlx::query(
        "INSERT INTO delivery_reservation \
             (reservation_id, document_id, fiscal_number, attempt_no, \
              dps_protocol_id, protocol_contract_version, \
              capability_profile_version, endpoint_config_revision, \
              envelope_hash) \
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?)",
    )
    .bind(&row.reservation_id[..])
    .bind(DbDocumentId(row.document_id))
    .bind(&row.fiscal_number)
    .bind(next_attempt)
    .bind(&row.dps_protocol_id)
    .bind(row.protocol_contract_version)
    .bind(row.capability_profile_version)
    .bind(row.endpoint_config_revision)
    .bind(&row.envelope_hash[..])
    .execute(&mut **tx)
    .await?;

    Ok(next_attempt)
}

/// A `delivery_reservation` row as read by [`get_active_for_fn`].  Field
/// order matches the SELECT below.  The outcome triple + marker are
/// `Option` (NULL until observed); the identity / binding columns are
/// always present.
#[derive(Clone, Debug)]
pub struct ReservationRow {
    pub reservation_id: ReservationId,
    pub document_id: DocumentId,
    pub fiscal_number: String,
    pub attempt_no: i64,
    pub state: String,
    pub call_started_at: Option<String>,
    pub dps_protocol_id: String,
    pub protocol_contract_version: i64,
    pub capability_profile_version: Option<i64>,
    pub endpoint_config_revision: Option<i64>,
    pub envelope_hash: [u8; 32],
    pub remote_correlation_id: Option<String>,
    pub submission_certainty: Option<String>,
    pub response_provenance: Option<String>,
    pub routing_class: Option<String>,
    pub created_at: String,
    pub updated_at: String,
}

/// Wire shape of a `delivery_reservation` row (runtime `query_as`).  A
/// derived `FromRow` struct (17 columns exceeds the 16-tuple `FromRow`
/// arity limit) — column-name based, mirrors the `payment_methods` /
/// `driver_tax_mapping` derive style.  The two identity BLOBs +
/// `envelope_hash` decode as `Vec<u8>` and are length-checked into fixed
/// arrays in [`get_active_for_fn`].
#[derive(sqlx::FromRow)]
struct ReservationRowRaw {
    reservation_id: Vec<u8>,
    document_id: Vec<u8>,
    fiscal_number: String,
    attempt_no: i64,
    state: String,
    call_started_at: Option<String>,
    dps_protocol_id: String,
    protocol_contract_version: i64,
    capability_profile_version: Option<i64>,
    endpoint_config_revision: Option<i64>,
    envelope_hash: Vec<u8>,
    remote_correlation_id: Option<String>,
    submission_certainty: Option<String>,
    response_provenance: Option<String>,
    routing_class: Option<String>,
    created_at: String,
    updated_at: String,
}

/// Return the single ACTIVE (fenced) reservation for `fiscal_number`, if
/// any.  "Active" is exactly the narrowed §3.1 `ux_reservation_active`
/// partial-unique predicate (migration 035, design §3.1): the in-flight
/// states (`RESERVED_NOT_STARTED` / `CALL_STARTED`) OR the record-then-apply
/// window (`OUTCOME_OBSERVED` with `apply_state = 'PENDING_APPLY'`).  Once
/// the outcome is applied (`apply_state = 'APPLIED'`) the row is NOT active
/// and releases the fence.  An unresolved outcome (SubmittedUnknown / -3 /
/// -12 / -6) rests `OUTCOME_OBSERVED` + `PENDING_APPLY` until a completion
/// marks it `APPLIED`, so it DOES keep its reservation active here (the fence
/// holds); `node_state.mode = STOP_MODE` additionally refuses new documents.
///
/// This predicate is byte-identical to the `ux_reservation_active` index and
/// the `delivery_reservation_no_replace` trigger clause (migration 035).  The
/// partial-unique index guarantees at most one such row per FN, so this
/// returns `Option`.  Read-only, pool-bound.
///
/// The active-reservation fence predicate body — the `state` disjunction shared,
/// byte-identical, by [`get_active_for_fn`], [`fn_fence_active_tx`], the
/// `ux_reservation_active` partial index and the `delivery_reservation_no_replace`
/// trigger clause (migration 035).  The conformance test `fence_predicate_byte_identity`
/// pins it against the migration SQL, so any drift fails CI.  Only ever interpolated
/// with this compile-time constant (never user input) → no SQL-injection surface.
pub const ACTIVE_FENCE_STATE_PREDICATE: &str = "state IN ('RESERVED_NOT_STARTED','CALL_STARTED') \
       OR (state = 'OUTCOME_OBSERVED' AND apply_state = 'PENDING_APPLY')";

/// CS-3 S7-2 — the **tx-bound** FN active-reservation fence.  Returns `true` when the
/// FN has an in-flight delivery reservation (the record-then-apply window, per the
/// §3.1 predicate).  A foreign FN-chain / offline writer MUST call this INSIDE its own
/// `BEGIN IMMEDIATE`, BEFORE its mutation, and fail-closed (refuse) when `true`: a
/// pool-bound read ([`get_active_for_fn`]) races the fence across connections (TOCTOU).
///
/// `apply_outcome` is the active reservation itself and MUST NOT self-fence.
///
/// **LIVE since the S7-1 cutover (#336):** reservations are minted on every online send,
/// so this fence answers real questions at every foreign-writer call site
/// (`stage_sign.rs`, `stage_offline_ack.rs`, `backlog_drain.rs`, `offline_code_replenish.rs`).
pub async fn fn_fence_active_tx(
    tx: &mut WriteTxConn<'_>,
    fiscal_number: &str,
) -> sqlx::Result<bool> {
    let active: i64 = sqlx::query_scalar(&format!(
        "SELECT EXISTS(SELECT 1 FROM delivery_reservation \
         WHERE fiscal_number = ? AND ({ACTIVE_FENCE_STATE_PREDICATE}))"
    ))
    .bind(fiscal_number)
    .fetch_one(&mut **tx)
    .await?;
    Ok(active == 1)
}

/// bd `PRRO_GATE-2fr` — the same fence predicate, read OUTSIDE a transaction.
///
/// For callers that must decide **before doing something irreversible off-box**, where the
/// tx-bound [`fn_fence_active_tx`] is structurally too late: it can only run inside the persist
/// envelope, and by then the wire call has already happened and DPS has already acted on it.
/// The T=112 replenish is the first such caller.
///
/// This does NOT replace the tx-bound check — it precedes it. The in-envelope call remains the
/// fail-closed authority and the TOCTOU backstop; this one exists to keep the request from
/// leaving the building at all. The same relationship the undrained-backlog guard already has
/// with its own persist-time invariants.
///
/// Soundness of the pool read: every caller holds the per-FN `acquire_fn_gate` lease (frozen
/// invariant #2), which serialises it against the write-path that creates reservations, so the
/// answer cannot change under it before the wire call. The tx-bound check then re-asks the
/// question under `BEGIN IMMEDIATE` anyway.
///
/// Reuses [`ACTIVE_FENCE_STATE_PREDICATE`] verbatim rather than restating it — the conformance
/// test `fence_predicate_byte_identity` pins that constant against the migration SQL, and a second
/// hand-written copy is exactly how two fences start disagreeing about what "active" means.
pub async fn fn_fence_active_pool(
    pool: &sqlx::SqlitePool,
    fiscal_number: &str,
) -> sqlx::Result<bool> {
    let active: i64 = sqlx::query_scalar(&format!(
        "SELECT EXISTS(SELECT 1 FROM delivery_reservation \
         WHERE fiscal_number = ? AND ({ACTIVE_FENCE_STATE_PREDICATE}))"
    ))
    .bind(fiscal_number)
    .fetch_one(pool)
    .await?;
    Ok(active == 1)
}

/// Advisory pool-bound read (see `fn_fence_active_pool`); production reads go through the
/// tx-bound fence and the boot-pass queries. Exercised by persistence tests.
pub async fn get_active_for_fn(
    pool: &sqlx::SqlitePool,
    fiscal_number: &str,
) -> sqlx::Result<Option<ReservationRow>> {
    let row: Option<ReservationRowRaw> = sqlx::query_as(&format!(
        "SELECT reservation_id, document_id, fiscal_number, attempt_no, state, \
                call_started_at, dps_protocol_id, protocol_contract_version, \
                capability_profile_version, endpoint_config_revision, envelope_hash, \
                remote_correlation_id, submission_certainty, response_provenance, \
                routing_class, created_at, updated_at \
         FROM delivery_reservation \
         WHERE fiscal_number = ? AND ({ACTIVE_FENCE_STATE_PREDICATE})"
    ))
    .bind(fiscal_number)
    .fetch_optional(pool)
    .await?;

    let Some(r) = row else { return Ok(None) };

    let reservation_id: [u8; 16] = r.reservation_id.as_slice().try_into().map_err(|_| {
        sqlx::Error::Decode(
            format!(
                "delivery_reservation.reservation_id: expected 16 bytes, got {}",
                r.reservation_id.len()
            )
            .into(),
        )
    })?;
    let doc_id_arr: [u8; 16] = r.document_id.as_slice().try_into().map_err(|_| {
        sqlx::Error::Decode(
            format!(
                "delivery_reservation.document_id: expected 16 bytes, got {}",
                r.document_id.len()
            )
            .into(),
        )
    })?;
    let envelope_hash: [u8; 32] = r.envelope_hash.as_slice().try_into().map_err(|_| {
        sqlx::Error::Decode(
            format!(
                "delivery_reservation.envelope_hash: expected 32 bytes, got {}",
                r.envelope_hash.len()
            )
            .into(),
        )
    })?;

    Ok(Some(ReservationRow {
        reservation_id,
        document_id: DocumentId::from_bytes(doc_id_arr),
        fiscal_number: r.fiscal_number,
        attempt_no: r.attempt_no,
        state: r.state,
        call_started_at: r.call_started_at,
        dps_protocol_id: r.dps_protocol_id,
        protocol_contract_version: r.protocol_contract_version,
        capability_profile_version: r.capability_profile_version,
        endpoint_config_revision: r.endpoint_config_revision,
        envelope_hash,
        remote_correlation_id: r.remote_correlation_id,
        submission_certainty: r.submission_certainty,
        response_provenance: r.response_provenance,
        routing_class: r.routing_class,
        created_at: r.created_at,
        updated_at: r.updated_at,
    }))
}

/// The authorization minted by [`authorize_submission`] — the SOLE permit for a wire call
/// (CS-3 Slice 3, design §2 lifetime authorization + sole-caller wire gate).
///
/// **Sealed capability (S7-0 gap 3).**  All fields are private and there is **no `Clone`**: a
/// caller cannot fabricate one, copy one to authorize a second wire, or rebind its bytes.  It is
/// minted only after the authorization transaction commits and is meant to be **consumed by value**
/// at the sole wire function (`submit_authorized`, Slice 7), which recomputes the envelope hash and
/// checks it against the snapshot carried here.  A caller with no `Authorization` performs ZERO wire
/// I/O.  It carries the immutable protocol binding + envelope hash of the authorized reservation so
/// the wire seam cannot be re-bound to different bytes after commit.
#[derive(Debug, PartialEq, Eq)]
pub struct Authorization {
    reservation_id: ReservationId,
    document_id: DocumentId,
    attempt_no: i64,
    /// The `node_state.delivery_generation` snapshot consumed by this authorization (`>= 1`).
    authorized_generation: i64,
    /// The immutable 32-byte envelope hash the wire call must carry (rebind guard).
    envelope_hash: [u8; 32],
    /// The immutable bound protocol id (`FSCO_ZZD` / `EVPZ_DPS`).
    dps_protocol_id: String,
    /// The immutable protocol contract version.
    protocol_contract_version: i64,
    /// The immutable capability profile version (`NULL` unless pinned; `>= 1`).
    capability_profile_version: Option<i64>,
    /// The immutable endpoint config revision (`NULL` unless pinned; `>= 1`).
    endpoint_config_revision: Option<i64>,
}

impl Authorization {
    /// The authorized reservation identity.
    pub fn reservation_id(&self) -> ReservationId {
        self.reservation_id
    }
    /// The authorized document.
    pub fn document_id(&self) -> DocumentId {
        self.document_id
    }
    /// The reservation attempt number.
    pub fn attempt_no(&self) -> i64 {
        self.attempt_no
    }
    /// The consumed generation snapshot (`>= 1`).
    pub fn authorized_generation(&self) -> i64 {
        self.authorized_generation
    }
    /// The immutable envelope hash the wire call must carry.
    pub fn envelope_hash(&self) -> &[u8; 32] {
        &self.envelope_hash
    }
    /// The immutable bound protocol id.
    pub fn dps_protocol_id(&self) -> &str {
        &self.dps_protocol_id
    }
    /// The immutable protocol contract version.
    pub fn protocol_contract_version(&self) -> i64 {
        self.protocol_contract_version
    }
    /// The immutable capability profile version (`NULL` unless pinned) — the 4th binding
    /// component `submit_authorized` echo-checks against the port snapshot (AO-2).
    pub fn capability_profile_version(&self) -> Option<i64> {
        self.capability_profile_version
    }
    /// The immutable endpoint config revision (`NULL` unless pinned) — the 5th binding
    /// component `submit_authorized` echo-checks against the port snapshot (AO-2).
    pub fn endpoint_config_revision(&self) -> Option<i64> {
        self.endpoint_config_revision
    }
}

/// The post-wire observation produced by the sole wire function
/// (`services::write_path::submit_authorized`, S7-1) — spec #4B `AttemptObservation`
/// (design §2 Layer 3, §4 step 1).
///
/// It is minted **only** by consuming an [`Authorization`] by value (its authority tuple is
/// therefore always genuine — copied from a sealed token that `authorize_submission` alone can
/// mint) and attaching the observed [`SubmissionEvidence`].  It carries **no wire capability**:
/// there is no method that reaches the DPS channel, so an `AttemptObservation` cannot authorize a
/// (second) wire.  It is the single value the record/apply path consumes AFTER the one wire call —
/// `record_outcome` reads its full authority tuple for the CAS; the caller's `classify` step reads
/// [`evidence`](Self::evidence) to derive the `ObservedOutcomeV1` + `EvidenceDiscriminant`.
///
/// **Not `Clone`.**  A wire produces exactly one post-wire value; duplicating it is meaningless
/// and disallowed (mirrors the sealed [`Authorization`] discipline).
#[derive(Debug)]
pub struct AttemptObservation {
    reservation_id: ReservationId,
    document_id: DocumentId,
    attempt_no: i64,
    authorized_generation: i64,
    envelope_hash: [u8; 32],
    dps_protocol_id: String,
    protocol_contract_version: i64,
    capability_profile_version: Option<i64>,
    endpoint_config_revision: Option<i64>,
    evidence: SubmissionEvidence,
}

impl AttemptObservation {
    /// Mint an `AttemptObservation` by **consuming** the [`Authorization`] that permitted the
    /// wire and attaching the observed evidence.  Consuming the token by value is what guarantees
    /// (a) the authority tuple is genuine and (b) the same token can never authorize a second wire
    /// (design §2 Layer 3).  This is the ONLY constructor.
    pub fn from_authorization(auth: Authorization, evidence: SubmissionEvidence) -> Self {
        Self {
            reservation_id: auth.reservation_id,
            document_id: auth.document_id,
            attempt_no: auth.attempt_no,
            authorized_generation: auth.authorized_generation,
            envelope_hash: auth.envelope_hash,
            dps_protocol_id: auth.dps_protocol_id,
            protocol_contract_version: auth.protocol_contract_version,
            capability_profile_version: auth.capability_profile_version,
            endpoint_config_revision: auth.endpoint_config_revision,
            evidence,
        }
    }

    /// The authorized reservation identity.
    pub fn reservation_id(&self) -> ReservationId {
        self.reservation_id
    }
    /// The authorized document.
    pub fn document_id(&self) -> DocumentId {
        self.document_id
    }
    /// The reservation attempt number.
    pub fn attempt_no(&self) -> i64 {
        self.attempt_no
    }
    /// The consumed generation snapshot (`>= 1`).
    pub fn authorized_generation(&self) -> i64 {
        self.authorized_generation
    }
    /// The immutable envelope hash the wire call carried.
    pub fn envelope_hash(&self) -> &[u8; 32] {
        &self.envelope_hash
    }
    /// The immutable bound protocol id.
    pub fn dps_protocol_id(&self) -> &str {
        &self.dps_protocol_id
    }
    /// The immutable protocol contract version.
    pub fn protocol_contract_version(&self) -> i64 {
        self.protocol_contract_version
    }
    /// The immutable capability profile version (`NULL` unless pinned).
    pub fn capability_profile_version(&self) -> Option<i64> {
        self.capability_profile_version
    }
    /// The immutable endpoint config revision (`NULL` unless pinned).
    pub fn endpoint_config_revision(&self) -> Option<i64> {
        self.endpoint_config_revision
    }
    /// The observed wire evidence — the caller's `classify` step derives the durable
    /// `ObservedOutcomeV1` + `EvidenceDiscriminant` from this before calling `record_outcome`.
    pub fn evidence(&self) -> &SubmissionEvidence {
        &self.evidence
    }
}

/// Why [`authorize_submission`] refused (no wire I/O happens on any of these).
#[derive(Debug, thiserror::Error)]
pub enum AuthorizeError {
    /// P2 lifetime call-once: this document EVER crossed `CALL_STARTED` before.  Refused by the
    /// explicit NOT-EXISTS guard (design §2) — the `ux_delivery_document_ever_started` index +
    /// `delivery_reservation_no_replace` historical clause are the fail-closed backstop.
    #[error("call-once: document already crossed CALL_STARTED")]
    CallOnceAlreadyStarted,
    /// The fresh RESERVED_NOT_STARTED insert was refused — the §3.1 FN fence already holds an
    /// active reservation, or a reservation-id / (document_id, attempt_no) collision.
    #[error("fence/collision on reserve: {0}")]
    FenceOrCollision(#[source] sqlx::Error),
    /// No `node_state` row exists for the fiscal number (the FN is not configured).
    #[error("node_state row missing for the fiscal number")]
    NodeStateMissing,
    /// The generation / pointer UPDATE did not affect exactly one row.
    #[error("node_state generation/pointer update did not affect exactly one row")]
    GenerationUpdateFailed,
    /// The RN → CALL_STARTED transition did not affect exactly one row.
    #[error("RN → CALL_STARTED transition did not affect exactly one row")]
    TransitionFailed,
    /// A lower-level SQLite error.
    #[error(transparent)]
    Db(sqlx::Error),
}

/// Authorize a wire submission for a document (CS-3 Slice 3, design §2).
///
/// In the caller's SINGLE `BEGIN IMMEDIATE`:
///   1. **call-once** (design §2): refuse if the document EVER crossed `CALL_STARTED`
///      (explicit `NOT EXISTS` on a non-NULL `call_started_at`);
///   2. **fence + reserve**: insert a fresh `RESERVED_NOT_STARTED` row — the `no_replace`
///      trigger enforces the §3.1 FN fence + the historical-document-started guard, so a
///      second active reservation for the FN or a re-reserve of a started document aborts;
///   3. **generation**: snapshot `node_state.delivery_generation`, advance it by one (the
///      monotone `034` trigger permits the increase), and point
///      `active_delivery_reservation_id` at the new reservation;
///   4. **marker**: transition `RESERVED_NOT_STARTED → CALL_STARTED`, committing
///      `call_started_at` + `authorized_generation` together (the `034` cs-pairing trigger
///      requires both).
///
/// Returns an [`Authorization`] on success.  Any refusal (call-once / fence / missing node /
/// non-single-row update) returns an [`AuthorizeError`]; the caller propagates it so the
/// whole transaction rolls back and NO wire I/O is performed (sole-caller wire gate).
///
/// **LIVE since the S7-1 cutover (PR #336):** the sole production caller is
/// `stage_send::run` (`stage_send.rs:1873`); this is no longer dormant.
pub async fn authorize_submission(
    tx: &mut WriteTxConn<'_>,
    row: NewReservation,
    call_started_at: &str,
) -> Result<Authorization, AuthorizeError> {
    let reservation_id = row.reservation_id;
    let document_id = row.document_id;
    let fiscal_number = row.fiscal_number.clone();
    // Capture the immutable protocol binding + envelope hash for the sealed token before `row`
    // moves into `insert` (they are the wire-seam rebind guard, plan §2.2).
    let envelope_hash = row.envelope_hash;
    let dps_protocol_id = row.dps_protocol_id.clone();
    let protocol_contract_version = row.protocol_contract_version;
    let capability_profile_version = row.capability_profile_version;
    let endpoint_config_revision = row.endpoint_config_revision;

    // 1. Explicit call-once guard (design §2) — belt with the DDL index + no_replace clause.
    let already_started: i64 = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM delivery_reservation \
         WHERE document_id = ? AND call_started_at IS NOT NULL)",
    )
    .bind(DbDocumentId(document_id))
    .fetch_one(&mut **tx)
    .await
    .map_err(AuthorizeError::Db)?;
    if already_started == 1 {
        return Err(AuthorizeError::CallOnceAlreadyStarted);
    }

    // 2. Reserve (RESERVED_NOT_STARTED). The no_replace trigger is the fail-closed backstop
    //    for the FN fence + historical-document-started guard.
    let attempt_no = insert(tx, row)
        .await
        .map_err(AuthorizeError::FenceOrCollision)?;

    // 3. Snapshot + advance the node fence generation, and point at the new reservation.
    let current_gen: i64 =
        sqlx::query_scalar("SELECT delivery_generation FROM node_state WHERE fiscal_number = ?")
            .bind(&fiscal_number)
            .fetch_optional(&mut **tx)
            .await
            .map_err(AuthorizeError::Db)?
            .ok_or(AuthorizeError::NodeStateMissing)?;
    let authorized_generation = current_gen + 1;

    let gen_rows = sqlx::query(
        "UPDATE node_state SET delivery_generation = ?, active_delivery_reservation_id = ? \
         WHERE fiscal_number = ?",
    )
    .bind(authorized_generation)
    .bind(&reservation_id[..])
    .bind(&fiscal_number)
    .execute(&mut **tx)
    .await
    .map_err(AuthorizeError::Db)?
    .rows_affected();
    if gen_rows != 1 {
        return Err(AuthorizeError::GenerationUpdateFailed);
    }

    // 4. RN → CALL_STARTED with the durable marker + generation snapshot (pair required by 034).
    let cs_rows = sqlx::query(
        "UPDATE delivery_reservation \
         SET state = 'CALL_STARTED', call_started_at = ?, authorized_generation = ? \
         WHERE reservation_id = ? AND state = 'RESERVED_NOT_STARTED'",
    )
    .bind(call_started_at)
    .bind(authorized_generation)
    .bind(&reservation_id[..])
    .execute(&mut **tx)
    .await
    .map_err(AuthorizeError::Db)?
    .rows_affected();
    if cs_rows != 1 {
        return Err(AuthorizeError::TransitionFailed);
    }

    Ok(Authorization {
        reservation_id,
        document_id,
        attempt_no,
        authorized_generation,
        envelope_hash,
        dps_protocol_id,
        protocol_contract_version,
        capability_profile_version,
        endpoint_config_revision,
    })
}

/// THE clause that tells a hold the TAX SERVICE is waited for from a hold it already answered for a
/// person, over a reservation `dr` and its document `fd`: the answer was lost (`TransientRetry`), or
/// a document of the drain was answered `-13`, "this register is not registered" — which says
/// nothing about the document ([`held_as_not_registered`]). Whoever tells the two apart reads this
/// text: the relation below, and the maintenance page over its own rows. `db::invariant_scan`
/// states the same by itself.
macro_rules! waits_for_the_tax_service_sql {
    () => {
        "(dr.routing_class = 'TransientRetry' \
          OR (dr.evidence_kind = 'Rejected' AND dr.evidence_text = 'NotRegisteredRro' \
              AND (fd.offline_fiscal_no IS NOT NULL OR fd.doc_type = 'OFFLINE_SESSION_END')))"
    };
}
pub(crate) use waits_for_the_tax_service_sql;

/// The resting TRANSIENT hold, as one relation: the reservation is `OUTCOME_OBSERVED` +
/// `PENDING_APPLY`, the tax service is waited for ([`waits_for_the_tax_service_sql!`]), it is the
/// node's active reservation at the node's current delivery generation, and its document rests
/// `SENDING`. Aliases: `dr` (`delivery_reservation`), `fd` (`fiscal_documents`), `ns` (`node_state`).
///
/// Shared, verbatim, by everything that reasons about such a hold: the held-evidence probe's
/// question, the held resolver's re-read of it (`services::reconciliation::held_resolution`), the
/// interrupted drain and [`authorize_resend`] — so the hold the resolver reasons about and the hold a
/// resend is permitted for are the same rows. Callers append `AND …` for their key. Only ever
/// interpolated as this compile-time constant (no user input).
pub const HELD_TRANSIENT_HOLD_FROM_WHERE: &str = concat!(
    "FROM delivery_reservation dr \
     JOIN fiscal_documents fd \
       ON fd.document_id = dr.document_id AND fd.fiscal_number = dr.fiscal_number \
     JOIN node_state ns ON ns.fiscal_number = dr.fiscal_number \
     WHERE dr.state = 'OUTCOME_OBSERVED' \
       AND dr.apply_state = 'PENDING_APPLY' \
       AND ",
    waits_for_the_tax_service_sql!(),
    " AND dr.reservation_id = ns.active_delivery_reservation_id \
       AND dr.authorized_generation = ns.delivery_generation \
       AND fd.state = 'SENDING'"
);

/// The resting hold WHATEVER its class: [`HELD_TRANSIENT_HOLD_FROM_WHERE`] without its
/// `waits_for_the_tax_service_sql!` clause (a unit test pins the two together), the same aliases.
/// The operator's
/// "send it again" ([`ResendAuthority::Operator`], bd `PRRO_GATE-frt` part 3) is permitted for the
/// hold of a definite refusal too, so its permit and its checks
/// (`services::reconciliation::delivery_retry`) read this relation and judge the class
/// themselves. Callers append `AND …` for their key. Only ever interpolated as this compile-time
/// constant (no user input).
pub const RESTING_HOLD_FROM_WHERE: &str = "FROM delivery_reservation dr \
     JOIN fiscal_documents fd \
       ON fd.document_id = dr.document_id AND fd.fiscal_number = dr.fiscal_number \
     JOIN node_state ns ON ns.fiscal_number = dr.fiscal_number \
     WHERE dr.state = 'OUTCOME_OBSERVED' \
       AND dr.apply_state = 'PENDING_APPLY' \
       AND dr.reservation_id = ns.active_delivery_reservation_id \
       AND dr.authorized_generation = ns.delivery_generation \
       AND fd.state = 'SENDING'";

/// Whose decision ONE resend of a held document's stored bytes is: the rules its permit checks
/// ([`authorize_resend`]) and the actor its journal rows carry (`stage_send::resend_held`). Both
/// send the SAME stored bytes through the same door, mint no reservation and record the attempt
/// the same way — and both only after the tax service's `lastChk` showed the held document's
/// PREDECESSOR (for the register's first document: no check at all — "no document of this
/// register"). Below, "its predecessor is proven by `lastChk`" means either.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ResendAuthority {
    /// Slice E1a — the held resolver, by itself (`held_resolution`), exactly its rules: a resting
    /// TRANSIENT hold ([`HELD_TRANSIENT_HOLD_FROM_WHERE`]), one of the resolver's document types,
    /// ONLINE origin, not a hold boot restored (NC-03), the bytes equal to the first send's, the node
    /// seed equal to the document's `previous_hash`, at most `max_wire_attempts` real attempts in
    /// total (the first send included), `min_gap_secs` since the newest. Slice E2 (bd
    /// `PRRO_GATE-e69` step 2): a DRAIN HOLD (`held_resolution::is_drain_hold`) is the resolver's
    /// too — of any document type, offline origin, NO seed check (its predecessor is proven on the
    /// wire by the `lastChk` that opened the resend arm); the cap, the restored-hold refusal and the
    /// bytes check as for an online document. For either, the minimum gap does not apply after a
    /// newest attempt that provably NEVER LEFT (the transport's `NoResponse{LocalHandshakeFailure}`
    /// evidence — the reservation's for the first send, the resend's own trace row for a resend):
    /// it was never in flight. The held END of the session being delivered
    /// (`held_resolution::is_held_session_end`) is the resolver's under the online rules.
    HeldResolver {
        max_wire_attempts: i64,
        min_gap_secs: i64,
    },
    /// bd `PRRO_GATE-frt` part 3 — the operator's «Передати ще раз»
    /// (`services::reconciliation::delivery_retry`), after the tax service's `lastChk` showed the
    /// held document's predecessor (for the register's first document: no check at all): a resting
    /// hold ([`RESTING_HOLD_FROM_WHERE`]) whose routing class is one that action sends again
    /// (`delivery_retry::class_sent_again`): OFFLINE origin, or an ONLINE `TransientRetry` hold of
    /// one of the resolver's document types; or the session's held END; not a hold boot restored,
    /// the bytes equal to the first send's. For an offline document NO seed check (its
    /// predecessor is proven on the wire, by that `lastChk`); an online one keeps the resolver's.
    /// NO cap (every operator re-send is a person's recorded decision; the cap guards the automatic
    /// re-send) — the minimum gap since the newest attempt stays. `actor` — the operator (`None`:
    /// the command line).
    Operator {
        min_gap_secs: i64,
        actor: Option<String>,
    },
}

impl ResendAuthority {
    /// The held resolver's authority, with its constants
    /// (`held_resolution::HELD_RESEND_MAX_WIRE_ATTEMPTS`, `HELD_RESEND_MIN_GAP_SECS`).
    pub fn held_resolver() -> Self {
        use crate::services::reconciliation::held_resolution::{
            HELD_RESEND_MAX_WIRE_ATTEMPTS, HELD_RESEND_MIN_GAP_SECS,
        };
        Self::HeldResolver {
            max_wire_attempts: HELD_RESEND_MAX_WIRE_ATTEMPTS,
            min_gap_secs: HELD_RESEND_MIN_GAP_SECS,
        }
    }

    /// The operator's authority, with the resolver's minimum gap.
    pub fn operator(actor: Option<&str>) -> Self {
        Self::Operator {
            min_gap_secs:
                crate::services::reconciliation::held_resolution::HELD_RESEND_MIN_GAP_SECS,
            actor: actor.map(str::to_string),
        }
    }

    /// The actor of the resend's journal rows.
    pub fn actor(&self) -> Option<&str> {
        match self {
            Self::HeldResolver { .. } => {
                Some(crate::services::reconciliation::held_resolution::HELD_RESOLVER_ACTOR)
            }
            Self::Operator { actor, .. } => actor.as_deref(),
        }
    }

    /// The cap on real wire attempts, the first send included (`None`: no cap).
    pub fn max_wire_attempts(&self) -> Option<i64> {
        match self {
            Self::HeldResolver {
                max_wire_attempts, ..
            } => Some(*max_wire_attempts),
            Self::Operator { .. } => None,
        }
    }

    /// The least time since the newest wire attempt.
    pub fn min_gap_secs(&self) -> i64 {
        match self {
            Self::HeldResolver { min_gap_secs, .. } | Self::Operator { min_gap_secs, .. } => {
                *min_gap_secs
            }
        }
    }
}

/// The permit for ONE resend of a held document's stored bytes (slice E1a) — minted only by
/// [`authorize_resend`], consumed by value at the resend door
/// (`services::write_path::submit::resubmit_held`).
///
/// **Sealed like [`Authorization`].** All fields are private and there is **no `Clone`**: a caller
/// cannot fabricate one or copy one into a second wire call. It carries the reservation's immutable
/// envelope hash and protocol binding, so the door can refuse any other bytes or any other binding
/// before the wire. It mints nothing in `delivery_reservation`: the reservation row, its evidence and
/// the delivery generation stay exactly as the first send left them.
#[derive(Debug, PartialEq, Eq)]
pub struct ResendPermit {
    reservation_id: ReservationId,
    document_id: DocumentId,
    envelope_hash: [u8; 32],
    dps_protocol_id: String,
    protocol_contract_version: i64,
    capability_profile_version: Option<i64>,
    endpoint_config_revision: Option<i64>,
    /// Which wire attempt of the document this permit is for (the first send was attempt 1).
    wire_attempt: i64,
    /// The `transport_trace.attempt_no` of the row minted WITH this permit (`is_probe = 0`): the
    /// attempt is spent the moment the permit exists.
    attempt_no: i32,
}

impl ResendPermit {
    /// The `transport_trace.attempt_no` recorded for this resend (the caller closes that row).
    pub fn attempt_no(&self) -> i32 {
        self.attempt_no
    }
    /// The held reservation the resend belongs to.
    pub fn reservation_id(&self) -> ReservationId {
        self.reservation_id
    }
    /// The held document.
    pub fn document_id(&self) -> DocumentId {
        self.document_id
    }
    /// The reservation's immutable envelope hash — the bytes the resend must carry.
    pub fn envelope_hash(&self) -> &[u8; 32] {
        &self.envelope_hash
    }
    /// The reservation's immutable bound protocol id.
    pub fn dps_protocol_id(&self) -> &str {
        &self.dps_protocol_id
    }
    /// The reservation's immutable protocol contract version.
    pub fn protocol_contract_version(&self) -> i64 {
        self.protocol_contract_version
    }
    /// The reservation's immutable capability profile version (`NULL` unless pinned).
    pub fn capability_profile_version(&self) -> Option<i64> {
        self.capability_profile_version
    }
    /// The reservation's immutable endpoint config revision (`NULL` unless pinned).
    pub fn endpoint_config_revision(&self) -> Option<i64> {
        self.endpoint_config_revision
    }
    /// Which wire attempt of the document this permit is for (2 = the first resend).
    pub fn wire_attempt(&self) -> i64 {
        self.wire_attempt
    }
}

/// Why [`authorize_resend`] refused. Nothing is written by the refusal itself; no wire I/O follows.
#[derive(Debug, thiserror::Error)]
pub enum ResendRefused {
    /// Not a resting transient hold: the reservation is not `OUTCOME_OBSERVED` + `PENDING_APPLY`
    /// with the tax service waited for ([`waits_for_the_tax_service_sql!`]), or not the node's active
    /// reservation at the current generation (a ruling applied it, a newer send superseded it), or
    /// its document no longer rests `SENDING`.
    #[error(
        "not a resting transient hold (applied, superseded, other routing class, or not SENDING)"
    )]
    NotHeld,
    /// Scope: the document type is not one the held resolver resolves (a `SHIFT_CLOSE`, a session's
    /// END whose stop escalated a shift, … stay the operator's ruling) — under the operator's
    /// authority too, for an online document.
    #[error("document type {doc_type} is not resent (operator-only)")]
    NotResendableType { doc_type: String },
    /// Scope (the resolver's authority): an offline-origin document that is NOT a drain hold
    /// (`held_resolution::is_drain_hold` — not a document of the register's session being
    /// delivered, or its drain stop sent a shift to manual reconciliation).
    #[error("offline-origin document that is not a transient hold of the drain: not resent")]
    OfflineOrigin,
    /// The operator's authority: the hold's routing class is not one the operator's action sends
    /// again (`delivery_retry::class_sent_again`).
    #[error("routing class {class:?} is not one the operator's resend sends again")]
    ClassNotRetried { class: Option<String> },
    /// Scope: boot rebuilt the register's `node_state` around this hold (NC-03) — operator-only.
    #[error("node_state was rebuilt at boot around this hold (NC-03): operator-only")]
    RestoredHold,
    /// The stored bytes do not hash to the envelope hash the first send recorded — the resend would
    /// put DIFFERENT bytes on the wire for the same local number.
    #[error("the stored signed bytes do not hash to the reservation's envelope hash")]
    BytesDiffer,
    /// Online-origin: the node's chain seed is no longer the document's `previous_hash`.
    #[error("online predecessor drift: the node seed is not the document's previous_hash")]
    SeedMoved,
    /// The document has used its wire attempts (the first send included).
    #[error("wire attempts spent: {used} of {max}")]
    AttemptsSpent { used: i64, max: i64 },
    /// The newest attempt may still be in flight at the tax service: its wire start is younger
    /// than the minimum gap. Nothing is recorded; ask again after `wait_secs`.
    #[error("the previous attempt may still be in flight: wait {wait_secs} s")]
    TooSoon { wait_secs: i64 },
    /// The tax service's "not registered" stands (`registration_check::suspicion_stands`): nothing
    /// is sent for the register, under either authority. The hold rests as it is.
    #[error("REGISTRATION_NOT_CONFIRMED: the tax service says the register is not registered")]
    RegistrationNotConfirmed,
    /// A lower-level SQLite error.
    #[error(transparent)]
    Db(sqlx::Error),
}

/// Permit ONE resend of a held document's stored bytes (slice E1a), inside the caller's
/// `BEGIN IMMEDIATE` — the only constructor of [`ResendPermit`].
///
/// Refuses unless ALL hold, in this order:
///   0. the tax service's "not registered" does not stand over the register
///      (`registration_check::suspicion_stands`, under either authority) — while it does, the
///      gateway may ask about the register and sends nothing for it
///      ([`ResendRefused::RegistrationNotConfirmed`]);
///   1. the reservation is a resting transient hold ([`HELD_TRANSIENT_HOLD_FROM_WHERE`]) —
///      `OUTCOME_OBSERVED` + `PENDING_APPLY`, the tax service waited for, the node's active reservation
///      at the current generation, its document `SENDING` ([`ResendRefused::NotHeld`]);
///   2. scope: a document type the held resolver resolves
///      (`held_resolution::AUTO_RESOLVABLE_DOC_TYPES`, [`ResendRefused::NotResendableType`]); online
///      origin ([`ResendRefused::OfflineOrigin`]); not a hold that boot restored around a lost
///      `node_state` row ([`ResendRefused::RestoredHold`]) — slice E2: a DRAIN HOLD
///      (`held_resolution::is_drain_hold`) passes the first two whatever its type, and the held
///      END of the session being delivered (`held_resolution::is_held_session_end`, online
///      origin) passes the first, under either authority;
///   3. `envelope_hash` (of the envelope the caller rebuilt from the stored signed file) equals the
///      reservation's stored envelope hash ([`ResendRefused::BytesDiffer`]);
///   4. the node seed equals the document's `previous_hash` — the 4-pre check of the first send,
///      repeated because time has passed ([`ResendRefused::SeedMoved`]) — or the seed is the last
///      of the offline documents the register sold over it, none of which has left
///      ([`only_an_undelivered_tail_stands_over`], under either authority) — not for a drain hold,
///      whose predecessor (for the register's first document: that there is no check at all) the
///      `lastChk` before the resend proved;
///   5. the document's real wire attempts (`transport_trace`, `is_probe = 0`, the first send
///      included) that MAY have reached the tax service — bd `PRRO_GATE-e69` step 3: not those
///      that provably never left (`attempts_that_may_have_left`) — are fewer than
///      `max_wire_attempts` ([`ResendRefused::AttemptsSpent`]);
///   6. the newest of them started on the wire (or, with no wire start recorded, was created) at
///      least `min_gap_secs` ago — the previous attempt may otherwise still be in flight at the tax
///      service ([`ResendRefused::TooSoon`]) — unless that newest attempt provably NEVER LEFT (slice
///      E2: the first send's reservation evidence, [`is_never_left_evidence`]; a resend's own trace
///      row, `transport_trace::NewestSend::resend_never_left`): it was never in flight.
///
/// Those are the held resolver's rules ([`ResendAuthority::HeldResolver`]). Under the
/// operator's authority ([`ResendAuthority::Operator`], bd `PRRO_GATE-frt` part 3) steps 1–2 read:
/// a resting hold of ANY routing class ([`RESTING_HOLD_FROM_WHERE`], [`ResendRefused::NotHeld`]),
/// an online document only of the types of step 2 or the session's held END
/// ([`ResendRefused::NotResendableType`]), its class
/// one the operator's action sends again (`delivery_retry::class_sent_again` — online only
/// `TransientRetry`, and the held END, whatever its class; [`ResendRefused::ClassNotRetried`]), not
/// a hold boot restored; step 3 the same;
/// step 4 for an online document only (an offline one's predecessor the `lastChk` proved); step 5
/// does not apply (no cap); step 6 the same, without the never-left exception.
///
/// On success it records the attempt — a `transport_trace` row (`is_probe = 0`, the stored envelope
/// hash, the document's own profile ids) — and returns the permit carrying its `attempt_no`: minting
/// a permit spends the attempt. The reservation row is NOT updated (its evidence stays the first
/// attempt's) and no reservation is minted (`authorize_submission` and migration 035 stay the only
/// way to a first send).
pub(crate) async fn authorize_resend(
    tx: &mut WriteTxConn<'_>,
    reservation_id: ReservationId,
    envelope_hash: &[u8; 32],
    authority: &ResendAuthority,
) -> Result<ResendPermit, ResendRefused> {
    use crate::services::reconciliation::delivery_retry::class_sent_again;
    use crate::services::reconciliation::held_resolution::{
        is_drain_hold, is_held_session_end, AUTO_RESOLVABLE_DOC_TYPES, NC03_RESTORED_EVENT,
    };
    use crate::services::registration_check;
    let register: Option<String> = sqlx::query_scalar(
        "SELECT fiscal_number FROM delivery_reservation WHERE reservation_id = ?",
    )
    .bind(&reservation_id[..])
    .fetch_optional(&mut **tx)
    .await
    .map_err(ResendRefused::Db)?;
    let register = register.ok_or(ResendRefused::NotHeld)?;
    if registration_check::suspicion_stands_on(&mut *tx, &register)
        .await
        .map_err(ResendRefused::Db)?
    {
        return Err(ResendRefused::RegistrationNotConfirmed);
    }
    let hold = match authority {
        ResendAuthority::HeldResolver { .. } => HELD_TRANSIENT_HOLD_FROM_WHERE,
        ResendAuthority::Operator { .. } => RESTING_HOLD_FROM_WHERE,
    };
    #[allow(clippy::type_complexity)]
    let row: Option<(
        Vec<u8>,         // dr.document_id
        Vec<u8>,         // dr.envelope_hash
        String,          // dr.dps_protocol_id
        i64,             // dr.protocol_contract_version
        Option<i64>,     // dr.capability_profile_version
        Option<i64>,     // dr.endpoint_config_revision
        Option<i64>,     // fd.offline_fiscal_no
        Option<Vec<u8>>, // fd.previous_hash
        Option<Vec<u8>>, // ns.last_known_unsigned_xml_sha256
        String,          // fd.doc_type
        String,          // fd.backend_profile_id
        String,          // fd.transport_profile_id
        bool,            // restored by the NC-03 boot rebuild
        Option<String>,  // dr.routing_class
    )> = sqlx::query_as(&format!(
        "SELECT dr.document_id, dr.envelope_hash, dr.dps_protocol_id, \
                dr.protocol_contract_version, dr.capability_profile_version, \
                dr.endpoint_config_revision, fd.offline_fiscal_no, fd.previous_hash, \
                ns.last_known_unsigned_xml_sha256, fd.doc_type, fd.backend_profile_id, \
                fd.transport_profile_id, \
                EXISTS(SELECT 1 FROM audit_log a WHERE a.event_type = ? \
                         AND a.entity_id = dr.fiscal_number \
                         AND json_extract(a.event_payload_json, '$.restored_reservation_id') \
                             = lower(hex(dr.reservation_id))), \
                dr.routing_class \
         {hold} AND dr.reservation_id = ?"
    ))
    .bind(NC03_RESTORED_EVENT)
    .bind(&reservation_id[..])
    .fetch_optional(&mut **tx)
    .await
    .map_err(ResendRefused::Db)?;
    let Some((
        doc_blob,
        stored_hash,
        dps_protocol_id,
        protocol_contract_version,
        capability_profile_version,
        endpoint_config_revision,
        offline_fiscal_no,
        previous_hash,
        node_seed,
        doc_type,
        backend_profile_id,
        transport_profile_id,
        restored,
        routing_class,
    )) = row
    else {
        return Err(ResendRefused::NotHeld);
    };
    // E2: whether the hold is a drain hold — the resolver's one definition
    // (`held_resolution::is_drain_hold`); read only under its authority.
    let drain_hold = match authority {
        ResendAuthority::HeldResolver { .. } => is_drain_hold(tx, reservation_id)
            .await
            .map_err(ResendRefused::Db)?,
        ResendAuthority::Operator { .. } => false,
    };
    // The held END of the session being delivered: sent again under either authority, by its own
    // one definition (its type is not one of `AUTO_RESOLVABLE_DOC_TYPES`).
    let held_end = is_held_session_end(tx, reservation_id)
        .await
        .map_err(ResendRefused::Db)?;

    match authority {
        ResendAuthority::HeldResolver { .. } => {
            // E2: a drain hold is the resolver's whatever its type; any other hold only of the
            // resolver's types (or the session's held END) and of ONLINE origin (E1a, unchanged).
            if !drain_hold && !held_end && !AUTO_RESOLVABLE_DOC_TYPES.contains(&doc_type.as_str()) {
                return Err(ResendRefused::NotResendableType { doc_type });
            }
            if offline_fiscal_no.is_some() && !drain_hold {
                return Err(ResendRefused::OfflineOrigin);
            }
        }
        ResendAuthority::Operator { .. } => {
            // An online document: only the holds the resolver's own resend arm may take.
            let online = offline_fiscal_no.is_none();
            if online && !held_end && !AUTO_RESOLVABLE_DOC_TYPES.contains(&doc_type.as_str()) {
                return Err(ResendRefused::NotResendableType { doc_type });
            }
            if !held_end && !class_sent_again(online, routing_class.as_deref()) {
                return Err(ResendRefused::ClassNotRetried {
                    class: routing_class,
                });
            }
        }
    }
    if restored {
        return Err(ResendRefused::RestoredHold);
    }

    if stored_hash.as_slice() != envelope_hash.as_slice() {
        return Err(ResendRefused::BytesDiffer);
    }
    // The permit carries the hash the FIRST send recorded (not the caller's), so the wire door
    // checks the actual envelope against the reservation itself.
    let stored_hash: [u8; 32] = stored_hash.as_slice().try_into().map_err(|_| {
        ResendRefused::Db(sqlx::Error::Decode(
            "delivery_reservation.envelope_hash != 32 bytes".into(),
        ))
    })?;

    // An online document's predecessor check, under either authority; an offline one (the
    // resolver's drain hold, E2, or the operator's re-send) has its predecessor proven by the
    // `lastChk` asked just before (`held_resolution::decide`). The one case where the seed stands
    // elsewhere and the document may still go: the register sold offline over it, and nothing of
    // what it sold has left (bd `PRRO_GATE-hdgz`).
    if offline_fiscal_no.is_none()
        && node_seed.as_deref() != previous_hash.as_deref()
        && !only_an_undelivered_tail_stands_over(
            tx,
            &doc_blob,
            previous_hash.as_deref(),
            node_seed.as_deref(),
        )
        .await
        .map_err(ResendRefused::Db)?
    {
        return Err(ResendRefused::SeedMoved);
    }

    let doc_arr: [u8; 16] = doc_blob.as_slice().try_into().map_err(|_| {
        ResendRefused::Db(sqlx::Error::Decode(
            "delivery_reservation.document_id != 16 bytes".into(),
        ))
    })?;
    let document_id = DocumentId::from_bytes(doc_arr);
    // A resting hold always has its first send's row; none at all would be a breach — refuse.
    let Some(newest) = crate::db::repositories::transport_trace::newest_send_tx(tx, document_id)
        .await
        .map_err(ResendRefused::Db)?
    else {
        return Err(ResendRefused::NotHeld);
    };
    let used = newest.sends;
    if let Some(max_wire_attempts) = authority.max_wire_attempts() {
        // bd `PRRO_GATE-e69` step 3: attempts that provably NEVER LEFT are not counted against
        // the cap — nothing of them reached the tax service.
        let counted = attempts_that_may_have_left(tx, reservation_id, document_id, used)
            .await
            .map_err(ResendRefused::Db)?;
        let within_budget = counted < max_wire_attempts;
        if !within_budget {
            return Err(ResendRefused::AttemptsSpent {
                used: counted,
                max: max_wire_attempts,
            });
        }
    }
    let min_gap_secs = authority.min_gap_secs();
    // E2: the gap guards a previous attempt that may still be in flight; one that provably never
    // left was never in flight (the resolver's authority, online and drain holds alike).
    let settled = newest.age_secs >= min_gap_secs
        || (matches!(authority, ResendAuthority::HeldResolver { .. })
            && newest_attempt_never_left(tx, reservation_id, &newest)
                .await
                .map_err(ResendRefused::Db)?);
    if !settled {
        return Err(ResendRefused::TooSoon {
            wait_secs: min_gap_secs - newest.age_secs,
        });
    }

    // The attempt is spent here, with the permit, in the caller's transaction.
    let attempt_no = crate::db::repositories::transport_trace::allocate_and_insert_tx(
        tx,
        document_id,
        crate::db::repositories::transport_trace::NewAttempt {
            backend_profile_id,
            transport_profile_id,
            request_envelope_sha256: stored_hash,
            // A real submit of the same bytes, not a probe: it counts against the budget.
            is_probe: false,
        },
    )
    .await
    .map_err(ResendRefused::Db)?;

    Ok(ResendPermit {
        reservation_id,
        document_id,
        envelope_hash: stored_hash,
        dps_protocol_id,
        protocol_contract_version,
        capability_profile_version,
        endpoint_config_revision,
        wire_attempt: used + 1,
        attempt_no,
    })
}

/// bd `PRRO_GATE-e69` step 3 — the document's real attempts (`sends`, the first send included)
/// that MAY have reached the tax service: all of them but those that provably never left (the
/// transport's `NoResponse{LocalHandshakeFailure}` evidence — the first send's on its
/// reservation, [`is_never_left_evidence`]; a resend's on its own closed `transport_trace` row,
/// `transport_trace::RESEND_NEVER_LEFT_ERROR_KIND`, which only the resend door writes). The
/// resolver's cap counts these; the evidence is the one slice E2's minimum-gap waiver reads.
async fn attempts_that_may_have_left(
    tx: &mut WriteTxConn<'_>,
    reservation_id: ReservationId,
    document_id: DocumentId,
    sends: i64,
) -> sqlx::Result<i64> {
    let resends_never_left: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM transport_trace \
         WHERE document_id = ? AND is_probe = 0 AND completed_at IS NOT NULL \
           AND error_kind IS ?",
    )
    .bind(crate::db::types::DbDocumentId(document_id))
    .bind(crate::db::repositories::transport_trace::RESEND_NEVER_LEFT_ERROR_KIND)
    .fetch_one(&mut **tx)
    .await?;
    let first: Option<(Option<String>, Option<String>)> = sqlx::query_as(
        "SELECT evidence_kind, evidence_text FROM delivery_reservation WHERE reservation_id = ?",
    )
    .bind(&reservation_id[..])
    .fetch_optional(&mut **tx)
    .await?;
    let first_never_left =
        first.is_some_and(|(kind, text)| is_never_left_evidence(kind.as_deref(), text.as_deref()));
    Ok(sends - resends_never_left - i64::from(first_never_left))
}

/// Slice E2 — did the document's NEWEST real attempt provably never leave (the transport's
/// `NoResponse{LocalHandshakeFailure}` evidence, [`is_never_left_evidence`])? The first send's
/// evidence is the reservation's own (the only real send so far: `newest.sends == 1`); a resend
/// records its evidence on its own `transport_trace` row
/// (`transport_trace::NewestSend::resend_never_left`), the reservation keeping the first send's.
/// Counting the document's real sends as this hold's attempts is the cap's own convention; a
/// newest row it cannot place says "no" (the gap then applies).
async fn newest_attempt_never_left(
    tx: &mut WriteTxConn<'_>,
    reservation_id: ReservationId,
    newest: &crate::db::repositories::transport_trace::NewestSend,
) -> sqlx::Result<bool> {
    if newest.sends != 1 {
        return Ok(newest.resend_never_left);
    }
    let evidence: Option<(Option<String>, Option<String>)> = sqlx::query_as(
        "SELECT evidence_kind, evidence_text FROM delivery_reservation WHERE reservation_id = ?",
    )
    .bind(&reservation_id[..])
    .fetch_optional(&mut **tx)
    .await?;
    Ok(evidence
        .is_some_and(|(kind, text)| is_never_left_evidence(kind.as_deref(), text.as_deref())))
}

/// [`authorize_resend`] for integration tests (the crate's `*_for_testing` seam pattern): the same
/// function, the same transaction contract, under the held resolver's authority with the given
/// limits. Production code calls [`authorize_resend`] only from `stage_send::resend_held` (pinned
/// by `tests/s7_p2_2_sole_seam.rs`).
#[cfg(any(test, feature = "test-support"))]
pub async fn authorize_resend_for_testing(
    tx: &mut WriteTxConn<'_>,
    reservation_id: ReservationId,
    envelope_hash: &[u8; 32],
    max_wire_attempts: i64,
    min_gap_secs: i64,
) -> Result<ResendPermit, ResendRefused> {
    authorize_resend(
        tx,
        reservation_id,
        envelope_hash,
        &ResendAuthority::HeldResolver {
            max_wire_attempts,
            min_gap_secs,
        },
    )
    .await
}

/// [`authorize_resend`] under any `authority`, for integration tests (the same seam pattern).
#[cfg(any(test, feature = "test-support"))]
pub async fn authorize_resend_as_for_testing(
    tx: &mut WriteTxConn<'_>,
    reservation_id: ReservationId,
    envelope_hash: &[u8; 32],
    authority: &ResendAuthority,
) -> Result<ResendPermit, ResendRefused> {
    authorize_resend(tx, reservation_id, envelope_hash, authority).await
}

/// Why [`record_outcome`] refused (nothing is mutated on any of these — fail-closed).
#[derive(Debug, thiserror::Error)]
pub enum RecordError {
    /// The record write did not match exactly one row under the FULL authority tuple
    /// (reservation id + document id + authorized generation + protocol binding + envelope
    /// hash) AND `state = 'CALL_STARTED'`. The reservation is not the authorized in-flight
    /// call — superseded, rebound to different bytes, the wrong token, or already recorded.
    /// A HARD error (plan §2.3 step 7): it must NOT fall back to any legacy record path.
    #[error("record authority CAS miss (not CALL_STARTED under this exact authority tuple)")]
    AuthorityMismatch,
    /// The reservation row vanished between the CAS and the node-effect read (structural breach).
    #[error("reservation row missing after record CAS")]
    ReservationMissing,
    /// A lower-level SQLite error. A migration-036 evidence-matrix `ABORT` surfaces here — an
    /// illegal/partial evidence combination rolls the whole record back (no half-written authority).
    #[error(transparent)]
    Db(sqlx::Error),
}

/// Durably record a wire outcome: `CALL_STARTED → OUTCOME_OBSERVED + PENDING_APPLY` (CS-3
/// Slice 7 gap 1, design §8 step 3 / plan §2.3 "record commit").
///
/// This is the production record boundary the apply / operator / boot paths were all built
/// around — each requires an `OUTCOME_OBSERVED + PENDING_APPLY` row, and until now nothing
/// minted one (the tests wrote the row directly). In the caller's single `BEGIN IMMEDIATE`,
/// AFTER the sole wire call has returned and been classified, it:
///   1. serializes the sealed [`ObservedOutcomeV1`] axes + [`EvidenceDiscriminant`] columns
///      onto the reservation row and transitions it to `OUTCOME_OBSERVED + PENDING_APPLY`;
///   2. matches on the FULL authority tuple carried by the post-wire [`AttemptObservation`]
///      (reservation id, document id, authorized generation, protocol binding, envelope hash)
///      AND `state = 'CALL_STARTED'` — `rows_affected != 1` is [`RecordError::AuthorityMismatch`]
///      (a hard error, never a legacy fallback: plan §2.3 step 7; a second record of an already
///      `OUTCOME_OBSERVED` row also lands here — record is call-once);
///   3. in the SAME transaction, applies the EARLY node-safety mode — a `-11` (`NodeBlocked`)
///      flips the node `BLOCKED`; any UNRESOLVED outcome (a `SUBMITTED_UNKNOWN` leaf, or a held
///      `-12`/`-6`/probe verdict) flips it `STOP_MODE`. NO fence release happens here (that is
///      [`apply_outcome`]) — record owns the durable evidence + the safety halt; apply owns the
///      seed / SFN / document / pointer projection.
///
/// The four axes + four evidence columns are written verbatim from the sealed types, so the
/// migration-036 fail-closed matrix is satisfied by construction whenever the caller's
/// [`ObservedOutcomeV1`] and [`EvidenceDiscriminant`] agree (both derive from one
/// `SubmissionEvidence`). An inconsistent combination trips the matrix trigger and surfaces as
/// [`RecordError::Db`] with the whole record rolled back.
///
/// **LIVE since the S7-1 cutover (PR #336):** `stage_send::run` records every wire outcome
/// through this (`stage_send.rs:1188`). Also exercised by
/// `tests/record_outcome.rs` today.
pub async fn record_outcome(
    tx: &mut WriteTxConn<'_>,
    obs: &AttemptObservation,
    outcome: &ObservedOutcomeV1,
    evidence: &EvidenceDiscriminant,
) -> Result<(), RecordError> {
    let cols = evidence.to_columns();
    let certainty = outcome.certainty();
    let node_effect = outcome.node_effect();
    let reservation_id = obs.reservation_id();
    let never_left_evidence = is_never_left_evidence(Some(cols.kind), cols.text.as_deref());
    let not_registered = is_not_registered_evidence(Some(cols.kind), cols.text.as_deref());

    // Record-then-apply commit under the full authority CAS + the CALL_STARTED predicate.
    let updated = sqlx::query(
        "UPDATE delivery_reservation SET \
             state = 'OUTCOME_OBSERVED', apply_state = 'PENDING_APPLY', \
             submission_certainty = ?, response_provenance = ?, routing_class = ?, \
             node_effect = ?, remote_correlation_id = ?, \
             evidence_kind = ?, evidence_text = ?, evidence_code = ?, evidence_digest = ? \
         WHERE reservation_id = ? AND document_id = ? AND authorized_generation = ? \
             AND dps_protocol_id = ? AND protocol_contract_version = ? \
             AND envelope_hash = ? \
             AND capability_profile_version IS ? AND endpoint_config_revision IS ? \
             AND state = 'CALL_STARTED'",
    )
    .bind(certainty.as_str())
    .bind(outcome.provenance().as_str())
    .bind(outcome.routing().map(|r| r.as_str()))
    .bind(node_effect.as_str())
    .bind(
        outcome
            .remote_correlation_id()
            .map(|b| b.as_str().to_string()),
    )
    .bind(cols.kind)
    .bind(cols.text)
    .bind(cols.code)
    .bind(cols.digest.map(|d| d.to_vec()))
    .bind(&reservation_id[..])
    .bind(DbDocumentId(obs.document_id()))
    .bind(obs.authorized_generation())
    .bind(obs.dps_protocol_id())
    .bind(obs.protocol_contract_version())
    .bind(&obs.envelope_hash()[..])
    .bind(obs.capability_profile_version())
    .bind(obs.endpoint_config_revision())
    .execute(&mut **tx)
    .await
    .map_err(RecordError::Db)?
    .rows_affected();
    if updated != 1 {
        return Err(RecordError::AuthorityMismatch);
    }

    // Early node-safety (plan §2.3 step 8): record owns the halt, apply owns the release. The
    // FN key lives on the row (not the token); read it back for the mode CAS.
    let fiscal_number: Option<String> = sqlx::query_scalar(
        "SELECT fiscal_number FROM delivery_reservation WHERE reservation_id = ?",
    )
    .bind(&reservation_id[..])
    .fetch_optional(&mut **tx)
    .await
    .map_err(RecordError::Db)?;
    let fiscal_number = fiscal_number.ok_or(RecordError::ReservationMissing)?;

    // CS-3 S7-1: an OFFLINE-ORIGIN reject is a HOLD in `apply_outcome` (§3.2 row 5: `if !online →
    // HeldNotAutoRelease`), for EVERY node_effect (the `!online` gate precedes the node_effect
    // match). The held doc rests `SENDING` + `PENDING_APPLY` and is never auto-released. Unlike an
    // ONLINE terminal reject (which apply releases to `REJECTED` and needs no halt), the held
    // offline reject MUST carry an EARLY durable STOP here — `record` owns the halt — so that
    //   (a) operator completion is reachable (the STOP marker is the completion gate), and
    //   (b) the invariant_scan quiescent-`SENDING` exemption (which admits a held pair ONLY when the
    //       node is STOP_MODE|BLOCKED) recognises this as a legitimate hold, not an orphan.
    // `NodeBlocked` (-11 offline) is handled by the BLOCKED branch below and already satisfies the
    // exemption; the query short-circuits on non-reject leaves (no read for Accepted/Unknown).
    // The session's END answered `-13` is held the same way (`held_as_not_registered`).
    let offline_reject_hold =
        cols.kind == "Rejected" && node_effect != NodeEffect::NodeBlocked && {
            let doc: Option<(String, Option<i64>)> = sqlx::query_as(
                "SELECT doc_type, offline_fiscal_no FROM fiscal_documents WHERE document_id = ?",
            )
            .bind(DbDocumentId(obs.document_id()))
            .fetch_optional(&mut **tx)
            .await
            .map_err(RecordError::Db)?;
            // offline-origin ⟺ offline_fiscal_no IS NOT NULL (mirrors apply_outcome's `online`).
            doc.is_some_and(|(doc_type, offline_fiscal_no)| {
                let online = offline_fiscal_no.is_none();
                !online || (not_registered && held_as_not_registered(&doc_type, online))
            })
        };

    // A send that never left (see `is_never_left_evidence`) of a document `apply_outcome` aborts:
    // nothing reached the tax service, so there is nothing to hold the register for — NO halt.
    let never_left_abort = never_left_evidence && {
        let doc: Option<(String, Option<i64>)> = sqlx::query_as(
            "SELECT doc_type, offline_fiscal_no FROM fiscal_documents WHERE document_id = ?",
        )
        .bind(DbDocumentId(obs.document_id()))
        .fetch_optional(&mut **tx)
        .await
        .map_err(RecordError::Db)?;
        matches!(doc, Some((doc_type, offline_fiscal_no))
            if never_left_abortable(&doc_type, offline_fiscal_no.is_none()))
    };

    if node_effect == NodeEffect::NodeBlocked {
        // `-11 ERROR_OFFLINE_168` — the FN is over the offline ceiling; block it (mirrors the
        // apply-time `-11` effect, set EARLY here so the halt survives even if apply is deferred).
        crate::db::repositories::node_state::set_mode_blocked_tx(tx, &fiscal_number)
            .await
            .map_err(RecordError::Db)?;
    } else if (certainty == SubmissionCertainty::SubmittedUnknown && !never_left_abort)
        || offline_reject_hold
        || matches!(
            node_effect,
            NodeEffect::MacReseedPending
                | NodeEffect::OperatorEscalation
                | NodeEffect::ProbeRequired
                | NodeEffect::WrapperBug
        )
    {
        // UNRESOLVED — a `SUBMITTED_UNKNOWN` leaf (NoResponse / UnknownStatus / SaveError /
        // probe), an OFFLINE-ORIGIN reject held by apply (`offline_reject_hold`), or a held reject
        // verdict (`-12` MacReseed, `-6` OperatorEscalation). Halt the node pending operator
        // completion. A clean `Accepted`, an ONLINE terminal `Rejected`, or an `FnConfigError`
        // reject is RESOLVED — the apply path releases it, so NO halt here (coherent with
        // `apply_outcome`'s auto-release / HELD split).
        crate::db::repositories::node_state::set_mode_stop_mode_tx(tx, &fiscal_number)
            .await
            .map_err(RecordError::Db)?;
    }
    Ok(())
}

/// The recorded evidence of a send whose request was NEVER WRITTEN: `NoResponse` with the cause
/// `LocalHandshakeFailure`, which the transport mints ONLY when tonic's own connect-failure error
/// (TCP connect or TLS handshake) is in the failed call's source chain — the request was never
/// handed to a connection (`transports::dps::grpc::failed_before_request_written`).
///
/// **The deliberate inconsistency.** Such a row keeps `submission_certainty = SUBMITTED_UNKNOWN`
/// (the domain classifies every `NoResponse` that way, and the 033 table CHECK forbids
/// `NOT_SUBMITTED` on a reservation that crossed `CALL_STARTED`). The certainty says "unknown";
/// the transport-minted evidence proves the request was never written; the gateway ACTS ON THE
/// EVIDENCE: [`record_outcome`] does not stop the register and [`apply_outcome`] aborts the
/// document (for [`never_left_abortable`] documents). `invariant_scan` checks the pairing: an
/// `ABORTED` document over a `SUBMITTED_UNKNOWN` reservation is clean only with this evidence.
pub fn is_never_left_evidence(kind: Option<&str>, text: Option<&str>) -> bool {
    kind == Some("NoResponse") && text == Some("LocalHandshakeFailure")
}

/// The documents a never-left send ABORTS, for the write path to serve the same request again
/// offline: online-origin sale, return and service cash in / out (operator 2026-12-12, F4: the
/// receipts are re-issued; a shift open and a Z keep the hold, as does every offline-origin
/// document of a drain, already issued offline).
pub fn never_left_abortable(doc_type: &str, online: bool) -> bool {
    online && matches!(doc_type, "SELL" | "RETURN" | "SERVICE_IN" | "SERVICE_OUT")
}

/// The recorded evidence of the answer `-13`, "this register is not registered" (bd
/// `PRRO_GATE-6ax5`). Never `-14` (`NotRegisteredSigner`), which shares its class.
pub fn is_not_registered_evidence(kind: Option<&str>, text: Option<&str>) -> bool {
    kind == Some("Rejected") && text == Some("NotRegisteredRro")
}

/// Does a document answered `-13` ([`is_not_registered_evidence`]) rest as a hold that waits for the
/// tax service, as after a lost answer? A document of the DRAIN does — the answer is about the
/// register and says nothing of a document that was issued already: every offline-issued one, and the
/// session's END, which only the drain sends. Any other online document is refused by it, unnumbered:
/// `REJECTED`. [`waits_for_the_tax_service_sql!`] says the same of the rows.
pub fn held_as_not_registered(doc_type: &str, online: bool) -> bool {
    !online || doc_type == "OFFLINE_SESSION_END"
}

/// The audit event of a never-left document's `Sending → Aborted` move ([`apply_outcome`]).
pub const SEND_NEVER_LEFT_ABORTED_EVENT: &str = "SEND_NEVER_LEFT_ABORTED";

/// The result of an [`apply_outcome`] call.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ApplyResult {
    /// `true` = the effects were applied and the reservation marked `APPLIED` this call;
    /// `false` = an idempotent no-op (already `APPLIED`, or the generation CAS found the row
    /// stale / superseded — no ledger / seed / fence mutation happened).
    pub applied: bool,
    /// Whether the online MAC-chain seed (`last_known_unsigned_xml_sha256`) was advanced.
    pub seed_advanced: bool,
    /// The server fiscal number stamped on the document (Accepted only).
    pub server_fiscal_no: Option<String>,
}

/// Why [`apply_outcome`] could not proceed (nothing is mutated on any of these).
#[derive(Debug, thiserror::Error)]
pub enum ApplyError {
    /// No reservation exists for the id.
    #[error("reservation not found")]
    ReservationNotFound,
    /// The reservation is not at `OUTCOME_OBSERVED` + `PENDING_APPLY` (nothing to apply).
    #[error("reservation is not OUTCOME_OBSERVED / PENDING_APPLY")]
    NotPendingApply,
    /// No `node_state` row for the fiscal number.
    #[error("node_state row missing")]
    NodeStateMissing,
    /// The immutable document row is gone.
    #[error("document row missing")]
    DocumentMissing,
    /// The recorded outcome is a HOLD (a `SubmittedUnknown` leaf, or an offline-origin reject):
    /// it must remain `PENDING_APPLY` under STOP_MODE and be resolved by the operator (Slice 5),
    /// never auto-released here (design §3.2 rows 5 / 7–9).
    #[error("outcome is a HOLD (offline reject / submitted-unknown) — operator completion only")]
    HeldNotAutoRelease,
    /// An online `Accepted` whose document carries no `unsigned_xml_sha256` to seed from.
    #[error("online Accepted has no unsigned_xml_sha256 to advance the seed")]
    MissingSeedHash,
    /// An `Accepted` row with no `evidence_text` (the accepted fiscal number).
    #[error("Accepted has no fiscal number (evidence_text)")]
    MissingFiscalNumber,
    /// The document could not leave `Sending` for its terminal state (wrong from-state / missing).
    #[error("document could not transition out of Sending: {0:?}")]
    DocTransitionFailed(crate::db::repositories::fiscal_documents::TransitionOutcome),
    /// A lower-level SQLite error.
    #[error(transparent)]
    Db(sqlx::Error),
}

/// Origin-sensitive repeatable apply of a recorded outcome (CS-3 Slice 4, design §3.2 + §4.3).
///
/// In the caller's single `BEGIN IMMEDIATE`, this re-reads the reservation + the immutable
/// document origin, runs the generation CAS
/// `{authorized_generation == node_state.delivery_generation AND active_delivery_reservation_id
/// == reservation_id}`, and — only for an **auto-release** outcome — performs the origin-split
/// effect and marks the reservation `APPLIED`, clearing the active pointer.  It is **repeatable
/// and idempotent**: a second call (or a stale-generation / already-APPLIED row) is a benign
/// no-op that mutates nothing.
///
/// Auto-release outcomes (design §3.2):
/// - `Accepted` (any origin): stamp the server fiscal number; **online** origin also advances the
///   seed (`offline_fiscal_no IS NULL`), **offline** origin performs **zero seed writes** (row 3);
/// - online-origin `Rejected` (definitive): no seed / no SFN; `NodeBlocked` flips node BLOCKED
///   (row 4 / row 6 online `-11`);
/// - `PreconditionFailed` / `SigningFailed` (safe NotSubmitted): local outcome only (row 10).
///
/// Everything else — a `SubmittedUnknown` leaf, or an **offline-origin** `Rejected` — is a HOLD:
/// [`ApplyError::HeldNotAutoRelease`] (it stays `PENDING_APPLY` under STOP_MODE for the operator,
/// Slice 5).
///
/// **LIVE since the S7-1 cutover (PR #336):** reached through the single apply funnel
/// `apply_orchestration::apply_recorded_outcome` (live send `stage_send.rs:1992` + boot
/// `reservation_boot_pass.rs:98`).
pub async fn apply_outcome(
    tx: &mut WriteTxConn<'_>,
    reservation_id: ReservationId,
) -> Result<ApplyResult, ApplyError> {
    #[allow(clippy::type_complexity)]
    let row: Option<(
        String,         // state
        Option<String>, // apply_state
        Option<i64>,    // authorized_generation
        String,         // fiscal_number
        Vec<u8>,        // document_id
        Option<String>, // evidence_kind
        Option<String>, // evidence_text
        Option<String>, // node_effect
    )> = sqlx::query_as(
        "SELECT state, apply_state, authorized_generation, fiscal_number, document_id, \
                evidence_kind, evidence_text, node_effect \
         FROM delivery_reservation WHERE reservation_id = ?",
    )
    .bind(&reservation_id[..])
    .fetch_optional(&mut **tx)
    .await
    .map_err(ApplyError::Db)?;
    let (
        state,
        apply_state,
        authed_gen,
        fiscal_number,
        doc_id_blob,
        evidence_kind,
        evidence_text,
        node_effect,
    ) = row.ok_or(ApplyError::ReservationNotFound)?;

    // Idempotent no-op if already applied; refuse if not yet observed.
    match apply_state.as_deref() {
        Some("APPLIED") => {
            return Ok(ApplyResult {
                applied: false,
                seed_advanced: false,
                server_fiscal_no: None,
            })
        }
        Some("PENDING_APPLY") if state == "OUTCOME_OBSERVED" => {}
        _ => return Err(ApplyError::NotPendingApply),
    }

    // Generation CAS: the reservation must still be the node's active, current-generation one.
    let ns: Option<(i64, Option<Vec<u8>>)> = sqlx::query_as(
        "SELECT delivery_generation, active_delivery_reservation_id FROM node_state \
         WHERE fiscal_number = ?",
    )
    .bind(&fiscal_number)
    .fetch_optional(&mut **tx)
    .await
    .map_err(ApplyError::Db)?;
    let (cur_gen, active_ptr) = ns.ok_or(ApplyError::NodeStateMissing)?;
    let is_current =
        authed_gen == Some(cur_gen) && active_ptr.as_deref() == Some(&reservation_id[..]);
    if !is_current {
        // Stale / superseded — drop WITHOUT any mutation (design §7 apply-replay).
        return Ok(ApplyResult {
            applied: false,
            seed_advanced: false,
            server_fiscal_no: None,
        });
    }

    // Immutable document origin.
    let doc_id_arr: [u8; 16] = doc_id_blob
        .as_slice()
        .try_into()
        .map_err(|_| ApplyError::Db(sqlx::Error::Decode("document_id != 16 bytes".into())))?;
    let doc_id = DocumentId::from_bytes(doc_id_arr);
    let doc: Option<(Option<i64>, Option<Vec<u8>>, String)> = sqlx::query_as(
        "SELECT offline_fiscal_no, unsigned_xml_sha256, doc_type FROM fiscal_documents \
         WHERE document_id = ?",
    )
    .bind(DbDocumentId(doc_id))
    .fetch_optional(&mut **tx)
    .await
    .map_err(ApplyError::Db)?;
    let (offline_fiscal_no, unsigned_sha, doc_type) = doc.ok_or(ApplyError::DocumentMissing)?;
    let online = offline_fiscal_no.is_none();

    // Classify the recorded outcome into auto-release vs HOLD, and compute effects.
    let mut seed_advanced = false;
    let mut stamped_sfn: Option<String> = None;
    match evidence_kind.as_deref() {
        // The send never left (`is_never_left_evidence`): the certainty column says
        // SUBMITTED_UNKNOWN; the transport-minted evidence proves the request was never written;
        // we act on the evidence. The document leaves `Sending` for the non-issued terminal
        // `Aborted` — no seed write (D2), no SFN, the lnd stays consumed — and the reservation is
        // released below like any auto-release (APPLIED, pointer cleared, fence released).
        Some("NoResponse")
            if is_never_left_evidence(Some("NoResponse"), evidence_text.as_deref())
                && never_left_abortable(&doc_type, online) =>
        {
            doc_from_sending(tx, doc_id, DocState::Aborted).await?;
            let payload = serde_json::json!({
                "fiscal_number": fiscal_number,
                "document_id": format!("{doc_id:?}"),
                "doc_type": doc_type,
                "reservation_id": reservation_id.iter().map(|b| format!("{b:02x}")).collect::<String>(),
                "submission_certainty": "SUBMITTED_UNKNOWN",
                "evidence_kind": "NoResponse",
                "evidence_text": "LocalHandshakeFailure",
            })
            .to_string();
            crate::db::repositories::audit_log::append_tx(
                tx,
                "fiscal_document",
                &format!("{doc_id:?}"),
                SEND_NEVER_LEFT_ABORTED_EVENT,
                crate::db::models::enums::Severity::Warning,
                None,
                Some(&payload),
            )
            .await
            .map_err(ApplyError::Db)?;
        }
        Some("Accepted") => {
            let sfn = evidence_text.ok_or(ApplyError::MissingFiscalNumber)?;
            fd_set_server_fiscal_no(tx, doc_id, &sfn).await?;
            if online {
                let sha = unsigned_sha.ok_or(ApplyError::MissingSeedHash)?;
                let arr: [u8; 32] = sha.as_slice().try_into().map_err(|_| {
                    ApplyError::Db(sqlx::Error::Decode(
                        "unsigned_xml_sha256 != 32 bytes".into(),
                    ))
                })?;
                node_advance_seed(tx, &fiscal_number, &arr).await?;
                seed_advanced = true;
            }
            // The issued document leaves `Sending` for the terminal issued state `Sent`
            // (D3: SFN stamped + online seed advanced ⟺ issued).
            doc_from_sending(tx, doc_id, DocState::Sent).await?;
            stamped_sfn = Some(sfn);
        }
        Some("Rejected") => {
            // Offline-origin reject is an operator HOLD (§3.2 row 5); the session's END answered
            // `-13` waits for the tax service.
            if !online
                || (is_not_registered_evidence(Some("Rejected"), evidence_text.as_deref())
                    && held_as_not_registered(&doc_type, online))
            {
                return Err(ApplyError::HeldNotAutoRelease);
            }
            // Online-origin: `-12` (MacReseedPending) and `-6` (OperatorEscalation) are held
            // for MAC/operator resolution (§3.2, plan §0.5) — they must NOT auto-release. `-11`
            // (NodeBlocked) releases the reservation but flips the node BLOCKED. Every other
            // definitive verdict releases outright.
            match node_effect.as_deref() {
                Some("MacReseedPending") | Some("OperatorEscalation") => {
                    return Err(ApplyError::HeldNotAutoRelease);
                }
                Some("NodeBlocked") => {
                    node_set_blocked(tx, &fiscal_number).await?;
                    // A definitive pre-SENT reject leaves `Sending` for `Rejected` (D2:
                    // seed NOT advanced, SFN NOT stamped — the row rests non-issued).
                    doc_from_sending(tx, doc_id, DocState::Rejected).await?;
                }
                _ => {
                    // A definitive pre-SENT reject leaves `Sending` for `Rejected` (D2:
                    // seed NOT advanced, SFN NOT stamped — the row rests non-issued).
                    // `-13`/`-14` (`FnConfigError`) among them. Round-2 #3 sent those two to
                    // `ErrorRetryable`; reversed 2026-12-27 (planner; bd `PRRO_GATE-6ax5`):
                    // nothing was numbered, so `Rejected` cannot double-issue, and the old
                    // route left the request open for ever over a document nobody could rule on.
                    doc_from_sending(tx, doc_id, DocState::Rejected).await?;
                }
            }
        }
        Some("PreconditionFailed") | Some("SigningFailed") => {
            // Safe NotSubmitted preflight failure — no wire, no issuance. The document is NOT
            // transitioned here: a NotSubmitted outcome pairs with a NotStarted reservation
            // (RN→OO, never CALL_STARTED — the generation↔certainty invariant), so it has no
            // in-flight `Sending` document to move. Local outcome only.
        }
        // SubmittedUnknown leaves (NoResponse / RemoteAuthStatus / UnknownStatus / SaveError /
        // CloseAmbiguous / MissingStatus / OkButNoFiscalNumber) and NULL evidence are HOLDs.
        _ => return Err(ApplyError::HeldNotAutoRelease),
    }

    // Mark APPLIED + clear the active pointer, atomically with the effects above.
    let applied_rows = sqlx::query(
        "UPDATE delivery_reservation SET apply_state = 'APPLIED' \
         WHERE reservation_id = ? AND apply_state = 'PENDING_APPLY'",
    )
    .bind(&reservation_id[..])
    .execute(&mut **tx)
    .await
    .map_err(ApplyError::Db)?
    .rows_affected();
    if applied_rows != 1 {
        return Err(ApplyError::NotPendingApply);
    }
    sqlx::query(
        "UPDATE node_state SET active_delivery_reservation_id = NULL WHERE fiscal_number = ?",
    )
    .bind(&fiscal_number)
    .execute(&mut **tx)
    .await
    .map_err(ApplyError::Db)?;

    Ok(ApplyResult {
        applied: true,
        seed_advanced,
        server_fiscal_no: stamped_sfn,
    })
}

// Thin adapters to the sibling repositories, mapping their sqlx errors into ApplyError and
// treating a missing-row (`false`) as a structural breach.
async fn fd_set_server_fiscal_no(
    tx: &mut WriteTxConn<'_>,
    doc_id: DocumentId,
    sfn: &str,
) -> Result<(), ApplyError> {
    let ok = crate::db::repositories::fiscal_documents::set_server_fiscal_no_tx(tx, doc_id, sfn)
        .await
        .map_err(ApplyError::Db)?;
    if ok {
        Ok(())
    } else {
        Err(ApplyError::DocumentMissing)
    }
}

async fn node_advance_seed(
    tx: &mut WriteTxConn<'_>,
    fn_id: &str,
    hash: &[u8; 32],
) -> Result<(), ApplyError> {
    let ok = crate::db::repositories::node_state::update_last_known_xml_sha_tx(tx, fn_id, hash)
        .await
        .map_err(ApplyError::Db)?;
    if ok {
        Ok(())
    } else {
        Err(ApplyError::NodeStateMissing)
    }
}

async fn node_set_blocked(tx: &mut WriteTxConn<'_>, fn_id: &str) -> Result<(), ApplyError> {
    crate::db::repositories::node_state::set_mode_blocked_tx(tx, fn_id)
        .await
        .map_err(ApplyError::Db)?;
    Ok(())
}

/// Move the document out of `Sending` to its terminal apply target (`Sent` on a clean accept,
/// `Rejected` on a definitive pre-SENT reject). Any non-`Applied` outcome (the document is not in
/// `Sending`) surfaces as an error so the whole apply rolls back — the pointer must never clear
/// while the document rests in `Sending`.
async fn doc_from_sending(
    tx: &mut WriteTxConn<'_>,
    doc_id: DocumentId,
    to: DocState,
) -> Result<(), ApplyError> {
    use crate::db::repositories::fiscal_documents::{transition_state, TransitionOutcome};
    let outcome = transition_state(tx, doc_id, DocState::Sending, to)
        .await
        .map_err(ApplyError::Db)?;
    match outcome {
        TransitionOutcome::Applied => Ok(()),
        other => Err(ApplyError::DocTransitionFailed(other)),
    }
}

/// List the reservations resting at `CALL_STARTED` (the crash-mid-send set) for boot resume.
///
/// A reservation only ever rests at `CALL_STARTED` if the node crashed after committing the
/// wire marker but before the outcome was recorded — a completed wire moves it to
/// `OUTCOME_OBSERVED`.  Returns `(reservation_id, fiscal_number)` for each; the caller resumes
/// each via [`resume_crashed_reservation`] in its own transaction (design §4.3 step 5).
/// Read-only, pool-bound.
pub async fn list_call_started_without_outcome(
    pool: &sqlx::SqlitePool,
) -> sqlx::Result<Vec<(ReservationId, String)>> {
    let rows: Vec<(Vec<u8>, String)> = sqlx::query_as(
        "SELECT reservation_id, fiscal_number FROM delivery_reservation WHERE state = 'CALL_STARTED'",
    )
    .fetch_all(pool)
    .await?;
    let mut out = Vec::with_capacity(rows.len());
    for (id, fscl) in rows {
        let arr: [u8; 16] = id.as_slice().try_into().map_err(|_| {
            sqlx::Error::Decode("delivery_reservation.reservation_id != 16 bytes".into())
        })?;
        out.push((arr, fscl));
    }
    Ok(out)
}

/// List the reservations resting at `OUTCOME_OBSERVED` + `PENDING_APPLY` (the recorded-but-not-yet-
/// applied set) for the boot-first apply pass (CS-3 S7-1 §7.2 step 2).
///
/// Companion to [`list_call_started_without_outcome`]: after boot normalises the crashed
/// `CALL_STARTED` rows, this enumerates every reservation whose outcome was recorded but whose apply
/// did not commit before a crash, so the shared [`apply_outcome`] orchestration can be replayed once
/// per row in its own transaction (design §4.3 / S7-1 §7.2). An `APPLIED` row (or a still-crashed
/// `CALL_STARTED` row) is excluded. Returns `(reservation_id, fiscal_number)`. Read-only, pool-bound.
pub async fn list_outcome_observed_pending_apply(
    pool: &sqlx::SqlitePool,
) -> sqlx::Result<Vec<(ReservationId, String)>> {
    let rows: Vec<(Vec<u8>, String)> = sqlx::query_as(
        "SELECT reservation_id, fiscal_number FROM delivery_reservation \
         WHERE state = 'OUTCOME_OBSERVED' AND apply_state = 'PENDING_APPLY'",
    )
    .fetch_all(pool)
    .await?;
    let mut out = Vec::with_capacity(rows.len());
    for (id, fscl) in rows {
        let arr: [u8; 16] = id.as_slice().try_into().map_err(|_| {
            sqlx::Error::Decode("delivery_reservation.reservation_id != 16 bytes".into())
        })?;
        out.push((arr, fscl));
    }
    Ok(out)
}

/// Boot-resume a crashed `CALL_STARTED` reservation (CS-3 Slice 4, design §4.3 step 5).
///
/// Converts, in the caller's single `BEGIN IMMEDIATE`, a `CALL_STARTED` reservation with no
/// recorded outcome to the durable `NoResponse { CrashedBeforeObservation }` leaf
/// (`SUBMITTED_UNKNOWN` / `NO_RESPONSE`) at `OUTCOME_OBSERVED` + `PENDING_APPLY`, and sets node
/// `STOP_MODE`.  This is a **local recovery write, NOT a synthetic DPS response and NOT a
/// resend** — boot performs no wire I/O.  The row then holds the FN fence (the §3.1
/// `OUTCOME_OBSERVED` + `PENDING_APPLY` slot) until operator completion (Slice 5).
///
/// Returns `true` if a `CALL_STARTED` row was converted, `false` if it was not in that state
/// (idempotent — a re-run after conversion is a no-op).
pub async fn resume_crashed_reservation(
    tx: &mut WriteTxConn<'_>,
    reservation_id: ReservationId,
    fiscal_number: &str,
) -> Result<bool, ApplyError> {
    let converted = sqlx::query(
        "UPDATE delivery_reservation \
         SET state = 'OUTCOME_OBSERVED', submission_certainty = 'SUBMITTED_UNKNOWN', \
             response_provenance = 'NO_RESPONSE', routing_class = 'TransientRetry', \
             apply_state = 'PENDING_APPLY', node_effect = 'NoNodeEffect', \
             evidence_kind = 'NoResponse', evidence_text = 'CrashedBeforeObservation' \
         WHERE reservation_id = ? AND state = 'CALL_STARTED'",
    )
    .bind(&reservation_id[..])
    .execute(&mut **tx)
    .await
    .map_err(ApplyError::Db)?
    .rows_affected()
        == 1;
    if converted {
        crate::db::repositories::node_state::set_mode_stop_mode_tx(tx, fiscal_number)
            .await
            .map_err(ApplyError::Db)?;
    }
    Ok(converted)
}

/// The typed operator resolution for a PENDING reservation (CS-3 Slice 5, design §3.4).
/// Trusted administrative input, always durable in the audit log at the call site.
#[derive(Clone, Debug)]
pub enum OperatorResolution {
    /// DPS accepted the document; the operator supplies the observed non-empty fiscal number.
    Accepted { fiscal_number: String },
    /// DPS did not accept it; the document goes to its manual/terminal state. ONLINE origin only
    /// (the offline analogue is [`NotAcceptedOffline`], which additionally cleans the OLA cohort).
    NotAccepted,
    /// CS-3 gap 4b — an OFFLINE-origin document DPS did not accept. Carries NO operator seed: the
    /// chain is rewound to the document's own immutable `previous_hash` (the value it saw at
    /// signing), and every LATER offline `OFFLINE_LOCAL_ACK` successor in the session is cancelled
    /// atomically (any later ISSUED successor fails the completion closed — a fork guard).
    NotAcceptedOffline,
    /// An OFFLINE-origin document DPS did not accept, and the offline documents behind it are still
    /// to be delivered: the held document is ruled out exactly as by [`Self::NotAcceptedOffline`],
    /// but its later `OFFLINE_LOCAL_ACK` successors are KEPT and the seed stays on the last of them.
    /// The drain re-chains them onto what the tax service last took before it sends the first one
    /// (`backlog_drain::look_before_the_first_send`). With no successor it IS `NotAcceptedOffline`
    /// (the seed rewound). Only a person's: the held resolver never rules it.
    NotAcceptedOfflineDeliverRest,
    /// `MacReseedPending` (-12): the operator supplies the corrected chain seed. ONLINE origin only.
    MacReseed { seed: [u8; 32] },
}

/// The node mode selected after a successful operator completion (design §3.4).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ModeTarget {
    /// No active offline session — the FN returns directly to ONLINE.
    Online,
    /// An active OPEN/DRAINING offline session must finish draining first.
    GoingOnline,
    /// B5 (§4.2) — the hold was under BLOCKED (an offline `-11`, over the 168h ceiling). Completion
    /// resolves the doc + clears the fence, but the over-ceiling node STAYS BLOCKED: it must NOT be
    /// re-enabled here (INV-05 — offline is bounded), un-blocking is a separate ceiling-recovery.
    Blocked,
}

impl ModeTarget {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Online => "ONLINE",
            Self::GoingOnline => "GOING_ONLINE",
            Self::Blocked => "BLOCKED",
        }
    }
}

/// The result of a successful [`complete_operator_pending`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CompletionResult {
    pub applied: bool,
    pub mode_target: ModeTarget,
    pub seed_advanced: bool,
    pub server_fiscal_no: Option<String>,
    /// CS-3 gap 4b — the OLA cohort successors cancelled by an offline not-accepted completion
    /// (`(document_id, lnd)`, in `lnd` order). Empty for every other resolution. The caller's
    /// Critical audit itemises these (P4 — the cancellation set must be on the record).
    pub cancelled_cohort: Vec<(DocumentId, i64)>,
    /// CS-3 gap 4b — the predecessor seed the chain was rewound to by an offline not-accepted
    /// completion: `None` = no rewind (any other resolution); `Some(None)` = rewound to GENESIS
    /// (the document chained off genesis); `Some(Some(h))` = rewound to the 32-byte predecessor hash.
    pub rewound_predecessor_seed: Option<Option<[u8; 32]>>,
    /// The offline documents behind the held one that a `NotAcceptedOfflineDeliverRest` completion
    /// left to be delivered (`(document_id, lnd)`, in `lnd` order) — then nothing was cancelled and
    /// the seed was not rewound; or the ones the register sold over an ONLINE document that is
    /// `Accepted` now — then the seed was not advanced. Empty for every other resolution, and for
    /// those with nothing behind the held document.
    pub kept_tail: Vec<(DocumentId, i64)>,
}

impl OperatorResolution {
    /// A ruling that an OFFLINE-origin document was not accepted — with the documents behind it
    /// cancelled or kept.
    pub fn rules_out_offline(&self) -> bool {
        matches!(
            self,
            Self::NotAcceptedOffline | Self::NotAcceptedOfflineDeliverRest
        )
    }
}

/// Why [`complete_operator_pending`] refused (nothing is mutated on any of these).
#[derive(Debug, thiserror::Error)]
pub enum CompletionError {
    #[error("reservation not found")]
    ReservationNotFound,
    #[error("reservation is not OUTCOME_OBSERVED / PENDING_APPLY")]
    NotPendingApply,
    #[error("node_state row missing")]
    NodeStateMissing,
    #[error("document row missing")]
    DocumentMissing,
    /// The full authority predicate failed: the stored generation no longer equals the node's,
    /// or the active pointer no longer names this reservation — the operator resolution is stale.
    #[error("stale authority (generation / active-pointer CAS miss)")]
    StaleAuthority,
    #[error("Accepted requires a non-empty fiscal number")]
    EmptyFiscalNumber,
    #[error("online Accepted has no unsigned_xml_sha256 to advance the seed")]
    MissingSeedHash,
    #[error("the document could not move Sending -> RMR: {0:?}")]
    DocTransitionFailed(crate::db::repositories::fiscal_documents::TransitionOutcome),
    /// CS-3 gap 4b — the resolution variant's origin claim contradicts the DB-derived origin
    /// (`NotAccepted` on an offline doc, or `NotAcceptedOffline` on an online doc). The DB row is
    /// the sole origin authority; a mismatch is fail-closed (else an offline seed rewind could
    /// clobber a live online chain).
    #[error("resolution origin does not match the document's origin")]
    OriginMismatch,
    /// CS-3 gap 4b — a `MacReseed` resolution on an OFFLINE-origin document. §3.4 has no offline
    /// MacReseed cell; refused rather than blindly advancing the offline seed (a fork hazard).
    #[error("MacReseed is not defined for an offline-origin document")]
    MacReseedNotOfflineDefined,
    /// MacReseed hardening (prod finding 2026-07-24) — a `MacReseed` resolution on a hold whose
    /// recorded `node_effect` is not `MacReseedPending` (i.e. not a `-12` BadHashPrev hold).
    /// MacReseed installs an operator-supplied chain seed; a hold that never asked for a reseed
    /// (a NoResponse / SubmittedUnknown crash hold, etc.) has no reseed warrant. Fail-closed BEFORE
    /// any mutation — nothing changed.
    #[error("MacReseed is only valid for a MacReseedPending (-12) hold")]
    MacReseedHoldMismatch,
    /// MacReseed hardening (prod finding 2026-07-24) — the operator-supplied MacReseed seed does not
    /// equal the expected chain tip (the last ISSUED doc's `unsigned_xml_sha256`, the value
    /// `invariant_scan` walks to). A wrong / stale / typo'd operator seed would re-base
    /// `node_state.last_known_unsigned_xml_sha256` to a value unrelated to the document chain and
    /// corrupt it (a later `ChainSeedMismatch`, with no fail-closed at the mutation). Fail-closed
    /// BEFORE any mutation — nothing changed.
    #[error("MacReseed seed does not match the expected chain tip")]
    MacReseedSeedMismatch,
    /// CS-3 gap 4b — a later offline successor in the session is already ISSUED (advanced the local
    /// MAC seed at OFFLINE_LOCAL_ACK: SENT / KVT1 / KVT2 / ERROR_RETRYABLE / REJECTED / RMR / ACK).
    /// Rewinding this predecessor would fork the chain — fail-closed, nothing mutated.
    #[error(
        "later offline successor is already issued (doc {0}, lnd {1}, state {2}) — fork guard"
    )]
    LaterSuccessorIssued(String, i64, String),
    /// CS-3 gap 4b — a later offline successor is mid-wire on the online ladder (`SENDING`).
    /// Fail-closed, nothing mutated.
    #[error("later offline successor is in-flight (doc {0}) — fork guard")]
    LaterSuccessorInFlight(String),
    /// CS-3 gap 4b — a later offline successor rests in a pre-OLA staging state
    /// (`PREPARED` / `SIGNED` / `ENCRYPTED`) that cannot legitimately exist for a committed offline
    /// cohort. Structural breach — fail-closed, nothing mutated.
    #[error("later offline successor in invalid staging state (doc {0}, state {1})")]
    LaterSuccessorInvalidState(String, String),
    /// The `STOP_MODE -> target` mode CAS matched no row: the node left STOP_MODE concurrently
    /// (a BLOCKED `-11` node, or a racing reset). The operator resolution is stale — the whole tx
    /// rolls back rather than APPLYING under an unexpected mode.
    #[error("node is not in STOP_MODE (mode CAS matched no row — stale resolution)")]
    NodeNotStopMode,
    #[error(transparent)]
    Db(sqlx::Error),
}

/// Operator completion of a PENDING reservation held under STOP_MODE (CS-3 Slice 5, design §3.4).
///
/// The single release surface for a `SubmittedUnknown` / crashed reservation. Runs in the caller's
/// `BEGIN IMMEDIATE` **after** the caller has performed the pre-transaction `status_rro` probe
/// (outside the tx — invariant #1); the caller passes the derived [`OperatorResolution`]. Steps:
///
/// 1. re-read the reservation (must be `OUTCOME_OBSERVED` + `PENDING_APPLY`);
/// 2. the full authority CAS — stored `authorized_generation` == node generation AND
///    `active_delivery_reservation_id` == this reservation ([`CompletionError::StaleAuthority`]
///    otherwise, whole tx rolls back);
/// 3. the origin-split effect per resolution:
///    - `Accepted{F}` — stamp F; **online** advances the seed from the document's immutable
///      `unsigned_xml_sha256` (left alone when the register sold offline over it: `kept_tail`),
///      **offline** performs zero seed writes (chain already advanced);
///    - `NotAccepted` (online) — document `Sending -> RequiresManualReconciliation`, marked ruled
///      out (`fiscal_documents::is_ruled_out`), seed unchanged;
///    - `MacReseed{seed}` — install the operator seed, move the document to its manual state
///      (unmarked: nobody ruled whether the tax service has it);
/// 4. mark `APPLIED` and clear the active pointer (the sole pointer-clearing branch, §3.4);
/// 5. select the mode target — `GOING_ONLINE` iff an active OPEN/DRAINING offline session exists,
///    else `ONLINE` — and CAS the node out of STOP_MODE.
///
/// **Fail-closed boundaries:** an origin-mismatched resolution → [`CompletionError::OriginMismatch`]
/// (the DB row is the sole origin authority); an **offline** `NotAcceptedOffline` cancels the OLA
/// cohort and rewinds the predecessor seed in this same tx, or refuses via the fork guards
/// [`CompletionError::LaterSuccessorIssued`] / [`CompletionError::LaterSuccessorInFlight`] /
/// [`CompletionError::LaterSuccessorInvalidState`] — never half-applied, since a partial cancel
/// would fork the chain. The two names this paragraph used to cite
/// (`ShiftFamilyNotSupported` / `OfflineCohortCleanupRequired`) no longer exist; a shift-family
/// document is NOT refused here — its shift-state edge is applied one layer up, by
/// `services::reconciliation::operator_completion::complete_operator_resolution` (bd
/// PRRO_GATE-k3y).
///
/// **Callers:** reached in production only through that orchestrator, which the admin CLI
/// `resolve-operator-pending` drives; called directly by operator-completion tests.
pub async fn complete_operator_pending(
    tx: &mut WriteTxConn<'_>,
    reservation_id: ReservationId,
    resolution: OperatorResolution,
) -> Result<CompletionResult, CompletionError> {
    let held = held_authority(tx, reservation_id).await?;
    let fiscal_number = held.fiscal_number.clone();
    let doc_id = held.doc_id;

    // Immutable document origin + family.
    #[allow(clippy::type_complexity)]
    let doc: Option<(
        Option<i64>,     // offline_fiscal_no
        Option<Vec<u8>>, // unsigned_xml_sha256
        Option<Vec<u8>>, // offline_session_id
        i64,             // lnd
        Option<Vec<u8>>, // previous_hash
    )> = sqlx::query_as(
        "SELECT offline_fiscal_no, unsigned_xml_sha256, offline_session_id, lnd, previous_hash \
         FROM fiscal_documents WHERE document_id = ?",
    )
    .bind(DbDocumentId(doc_id))
    .fetch_optional(&mut **tx)
    .await
    .map_err(CompletionError::Db)?;
    let (offline_fiscal_no, unsigned_sha, offline_session_id, doc_lnd, doc_previous_hash) =
        doc.ok_or(CompletionError::DocumentMissing)?;
    let online = offline_fiscal_no.is_none();

    // CS-3 gap 4b — origin cross-check: the DB row is the SOLE origin authority (the resolution
    // variant supplies payload/intent only). A variant whose origin contradicts the row is
    // fail-closed BEFORE any mutation — an offline seed rewind on an online doc (or vice versa)
    // would fork a live chain. Online shift-family is handled uniformly here (the shift-state
    // projection is the operator-completion service's `apply_shift_transition`); offline
    // shift-family is likewise doc/cohort/seed here + the OLPD/CLPD rollback in the service.
    match &resolution {
        OperatorResolution::NotAccepted if !online => return Err(CompletionError::OriginMismatch),
        r if r.rules_out_offline() && online => return Err(CompletionError::OriginMismatch),
        OperatorResolution::MacReseed { .. } if !online => {
            return Err(CompletionError::MacReseedNotOfflineDefined)
        }
        _ => {}
    }

    // MacReseed hardening (prod finding 2026-07-24) — the `-12` seed is supplied by the operator by
    // hand, so validate it fail-closed BEFORE any mutation. Without this a wrong / stale / typo'd
    // seed silently re-bases `node_state.last_known_unsigned_xml_sha256` to a value unrelated to the
    // document chain and corrupts it (surfaced only later by `invariant_scan` as `ChainSeedMismatch`,
    // with no fail-closed at the mutation). The cross-check above already guaranteed `online` here.
    if let OperatorResolution::MacReseed { seed } = &resolution {
        // (A) hold-type gate — MacReseed is defined ONLY for a `-12` MacReseedPending hold (§3.2).
        // A hold that never asked for a reseed (a NoResponse / SubmittedUnknown crash hold, etc.)
        // carries no reseed warrant: refuse rather than install an operator seed it did not request.
        if held.node_effect.as_deref() != Some("MacReseedPending") {
            return Err(CompletionError::MacReseedHoldMismatch);
        }
        // (B) expected-tip gate — the corrected seed must equal the ACTIVE chain tip (bd
        // PRRO_GATE-2nk): NOT merely the last issued doc's hash, because after a prior
        // `NotAcceptedOffline` rewind the tip is the held doc's own `previous_hash` (possibly a
        // non-doc T=112 seed). Using `active_chain_tip_unsigned_xml_sha256` here means a legitimate
        // reseed on a rewound FN is ACCEPTED (not rejected against a resurrected doc hash); any other
        // value IS a `ChainSeedMismatch` by definition, so a wrong operator seed still fails closed.
        let expected_tip =
            crate::db::repositories::fiscal_documents::active_chain_tip_unsigned_xml_sha256(
                &mut **tx,
                &fiscal_number,
            )
            .await
            .map_err(CompletionError::Db)?;
        // bd PRRO_GATE-3uo — the expected tip is not always LOCALLY REPRESENTABLE.
        //
        // After an ambiguous T=112 (connection lost mid-call, DPS processed it —
        // live-captured 2026-07-31, bd PRRO_GATE-2ds) DPS advanced its tip to
        // `sha256(request_xml)` while we advanced nothing: the ambiguous arm
        // returns before the persist envelope, so there is no witness, no doc
        // carries the value, and the request XML is discarded. `active_chain_tip`
        // therefore stays at the STALE tip and can NEVER equal the seed the
        // operator must supply.
        //
        // Before this disjunct existed, that was not a deadlock but a TRAP:
        // guard-B accepted ONLY the stale value (the one known to be wrong) and
        // refused the correct one, so the single action the operator was
        // permitted re-installed the stale tip, the next send earned `-12` again,
        // and the node returned to STOP_MODE — a loop with no exit in which every
        // turn looked like the operator had done something.
        //
        // The way out is that DPS NAMES its expected tip, in the `store` field of
        // the very `-12` that created this hold, and `stage_send` records that
        // message durably on the attempt. So: accept a seed the PEER corroborates.
        //
        // This does NOT weaken the 2026-07-24 hardening (PR #338) that this guard
        // exists for — it strengthens it. Before, the operator seed had to match
        // one value we computed; now it must match that OR something DPS actually
        // said over an authenticated channel. A hand-typed or stale seed matching
        // NEITHER is still refused, which is the whole point of the guard: a wrong
        // seed silently re-bases the chain and surfaces only later as a
        // `ChainSeedMismatch`.
        if expected_tip.as_deref() != Some(&seed[..]) {
            let corroborated =
                crate::db::repositories::transport_trace::last_attempt_error_message_tx(tx, doc_id)
                    .await
                    .map_err(CompletionError::Db)?
                    .as_deref()
                    .and_then(crate::services::write_path::mac_recovery::regex_extract_store_hash)
                    .is_some_and(|peer_tip| peer_tip == *seed);
            if !corroborated {
                return Err(CompletionError::MacReseedSeedMismatch);
            }
        }
    }

    let mut seed_advanced = false;
    let mut stamped_sfn: Option<String> = None;
    let mut cancelled_cohort: Vec<(DocumentId, i64)> = Vec::new();
    let mut rewound_predecessor_seed: Option<Option<[u8; 32]>> = None;
    let mut kept_tail: Vec<(DocumentId, i64)> = Vec::new();
    match &resolution {
        OperatorResolution::Accepted { fiscal_number: f } => {
            if f.is_empty() {
                return Err(CompletionError::EmptyFiscalNumber);
            }
            fd_set_server_fiscal_no(tx, doc_id, f)
                .await
                .map_err(completion_from_apply)?;
            if online {
                // The register sold offline over it (bd `PRRO_GATE-hdgz`): the seed stays at the
                // last of those documents — it is the register's chain — and the drain re-chains
                // them onto this one before its first send.
                kept_tail = undelivered_tail_over(tx, &fiscal_number, doc_lnd).await?;
            }
            if online && kept_tail.is_empty() {
                let sha = unsigned_sha.ok_or(CompletionError::MissingSeedHash)?;
                let arr: [u8; 32] = sha.as_slice().try_into().map_err(|_| {
                    CompletionError::Db(sqlx::Error::Decode(
                        "unsigned_xml_sha256 != 32 bytes".into(),
                    ))
                })?;
                node_advance_seed(tx, &fiscal_number, &arr)
                    .await
                    .map_err(completion_from_apply)?;
                seed_advanced = true;
            }
            // Accepted = issued: the document leaves `Sending` for the terminal issued state
            // `Sent` (core fix — completion previously stamped SFN/seed + cleared the pointer but
            // left the document resting in `Sending`, violating the no-non-terminal-at-quiescence
            // pin). Atomic with the SFN/seed above.
            doc_from_sending(tx, doc_id, DocState::Sent)
                .await
                .map_err(completion_from_apply)?;
            stamped_sfn = Some(f.clone());
        }
        OperatorResolution::NotAccepted => {
            // Online-origin not-accepted (the cross-check ensured `online`): manual/terminal,
            // marked ruled out like an offline one. The seed is unchanged, and so is every
            // reader of the chain: the document never moved the seed (it was not issued), so its
            // `previous_hash` — what the mark makes the tip projection answer — IS the seed.
            mark_ruled_out(tx, doc_id).await?;
            doc_to_rmr(tx, doc_id).await?;
        }
        OperatorResolution::NotAcceptedOffline
        | OperatorResolution::NotAcceptedOfflineDeliverRest => {
            // CS-3 gap 4b (the cross-check ensured `!online`): atomically cancel the later OLA
            // cohort (fork guard — any later ISSUED successor fails closed) + rewind the chain to
            // THIS document's own immutable `previous_hash`, then move the doc manual/terminal.
            let session = offline_session_id.as_deref().ok_or_else(|| {
                CompletionError::Db(sqlx::Error::Decode(
                    "offline not-accepted document has no offline_session_id".into(),
                ))
            })?;
            let successors = undelivered_successors(tx, &fiscal_number, session, doc_lnd).await?;
            let deliver_rest = matches!(
                resolution,
                OperatorResolution::NotAcceptedOfflineDeliverRest
            );
            if deliver_rest && !successors.is_empty() {
                // «Deliver the rest»: nothing is cancelled and the seed is NOT rewound — the
                // register's next document chains after the last kept one. The first kept document
                // chains from the held one's own hash until the drain re-chains the tail.
                kept_tail = successors;
            } else {
                cancel_successors(tx, &successors).await?;
                // The held document may itself be one a «deliver the rest» ruling kept, sent and
                // held before any re-chain: then its `previous_hash` is a ruled-out document's own
                // hash, and the chain goes back to what the tax service last took.
                let prev: Option<[u8; 32]> =
                    match crate::db::repositories::fiscal_documents::last_taken_before(
                        &mut **tx,
                        &fiscal_number,
                        doc_previous_hash,
                    )
                    .await
                    .map_err(CompletionError::Db)?
                    .hash
                    {
                        Some(v) => Some(v.as_slice().try_into().map_err(|_| {
                            CompletionError::Db(sqlx::Error::Decode(
                                "previous_hash != 32 bytes".into(),
                            ))
                        })?),
                        None => None,
                    };
                // Rewind (Some -> predecessor, None -> genesis NULL). `false` = missing FN -> breach.
                let ok = crate::db::repositories::node_state::set_last_known_xml_sha_nullable_tx(
                    tx,
                    &fiscal_number,
                    prev.as_ref(),
                )
                .await
                .map_err(CompletionError::Db)?;
                if !ok {
                    return Err(CompletionError::NodeStateMissing);
                }
                cancelled_cohort = successors;
                rewound_predecessor_seed = Some(prev);
            }
            // Mark the held doc CHAIN-SUPERSEDED: its MAC contribution was rewound away, so the
            // active-chain-tip projection (`active_chain_tip_unsigned_xml_sha256`, used by NC-03 boot +
            // MacReseed guard-B + the `invariant_scan` seed check) reads THIS doc's `previous_hash` as
            // the tip — otherwise an NC-03 boot resurrects THIS doc's hash instead of the rewound seed
            // (H0). SAME tx as the rewind + `doc_to_rmr` (atomicity is load-bearing:
            // a crash between a committed rewind and a separate marker write would leave seed=H0 with
            // no marker → boot re-picks H1). `is_issued`/RMR-state alone never marks (bd
            // PRRO_GATE-2nk). With the tail kept it says the same — the tax service never took
            // it — and the tip is the tail's last.
            mark_ruled_out(tx, doc_id).await?;
            doc_to_rmr(tx, doc_id).await?;
        }
        OperatorResolution::MacReseed { seed } => {
            // bd PRRO_GATE-c88 — read node_state BEFORE the advance: we need both the
            // allocator ordinal for the witness AND the tip the seed is replacing.
            let ns_before = crate::db::repositories::node_state::get_tx(tx, &fiscal_number)
                .await
                .map_err(CompletionError::Db)?
                .ok_or(CompletionError::NodeStateMissing)?;
            node_advance_seed(tx, &fiscal_number, seed)
                .await
                .map_err(completion_from_apply)?;
            // bd PRRO_GATE-c88 — durable witness, in THIS tx.
            //
            // A MacReseed is the FOURTH mover of the chain seed and was the only one
            // without a witness. The other two non-document movers have them —
            // migration 040 for a T=112 (bd hpc) and `chain_superseded_at` for the
            // `NotAcceptedOffline` rewind (bd 2nk) — and every consumer reads the tip
            // through the ONE projection `active_chain_tip_unsigned_xml_sha256`, which
            // folds those witnesses in. Without a row here that projection cannot see
            // the operator's seed at all.
            //
            // It stayed invisible because guard-B has two disjuncts. Under (i) the seed
            // EQUALS the last-issued tip, so the ledger walk agrees and nothing looks
            // wrong — and that is the only case any test covered. Under (ii), the
            // CORROBORATED path (the seed is the value DPS named in its `-12 store`
            // field, i.e. the real `-12` recovery), the seed is a NON-DOCUMENT value:
            // the next issued document chains onto it and `invariant_scan` reports a
            // permanent `ChainBreak` after a SANCTIONED operator recovery. Found by the
            // peer-tip axis phase B, on the first trajectory that could reach it.
            //
            // WRITTEN ONLY WHEN THE SEED ACTUALLY MOVES. The first cut wrote
            // unconditionally, arguing uniformity is cheaper to keep true — and that
            // argument lost to evidence: `hpc_t112_nc03::guard_b_accepts_reseed_to_hs_
            // rejects_hp` reseeds to the value a T=112 witness ALREADY records, in the
            // same second, and hit `UNIQUE(fiscal_number, created_at, new_seed)`. The
            // constraint was right and the reasoning was wrong: a reseed that installs
            // the tip the node already holds is not a transition, and recording it as
            // one is both a lie and a collision. `INSERT OR IGNORE` would have buried
            // that signal instead of heeding it.
            //
            // Atomicity is load-bearing exactly as for the T=112 witness: same
            // `with_immediate` as the seed write, so there is no window where the seed
            // moved and the witness did not.
            if ns_before.last_known_unsigned_xml_sha256.as_ref() != Some(seed) {
                crate::db::repositories::chain_seed_transitions::insert_seed_transition_tx(
                    tx,
                    &fiscal_number,
                    ns_before.next_lnd,
                    seed,
                    crate::db::repositories::chain_seed_transitions::SOURCE_MAC_RESEED,
                )
                .await
                .map_err(CompletionError::Db)?;
            }
            seed_advanced = true;
            doc_to_rmr(tx, doc_id).await?;
        }
    }

    let mode_target = release_held(tx, reservation_id, held).await?;
    Ok(CompletionResult {
        applied: true,
        mode_target,
        seed_advanced,
        server_fiscal_no: stamped_sfn,
        cancelled_cohort,
        rewound_predecessor_seed,
        kept_tail,
    })
}

/// A resting hold whose authority holds ([`held_authority`]).
struct HeldAuthority {
    fiscal_number: String,
    doc_id: DocumentId,
    node_effect: Option<String>,
    /// The mode the register is held in.
    cur_mode: String,
}

/// The first step of every completion of a hold: the reservation rests `OUTCOME_OBSERVED` +
/// `PENDING_APPLY`, and the full authority CAS (design §3.4) names it. Reads only.
async fn held_authority(
    tx: &mut WriteTxConn<'_>,
    reservation_id: ReservationId,
) -> Result<HeldAuthority, CompletionError> {
    #[allow(clippy::type_complexity)]
    let row: Option<(
        String,
        Option<String>,
        Option<i64>,
        String,
        Vec<u8>,
        Option<String>,
    )> = sqlx::query_as(
        "SELECT state, apply_state, authorized_generation, fiscal_number, document_id, \
             node_effect FROM delivery_reservation WHERE reservation_id = ?",
    )
    .bind(&reservation_id[..])
    .fetch_optional(&mut **tx)
    .await
    .map_err(CompletionError::Db)?;
    let (state, apply_state, authed_gen, fiscal_number, doc_id_blob, node_effect) =
        row.ok_or(CompletionError::ReservationNotFound)?;
    if state != "OUTCOME_OBSERVED" || apply_state.as_deref() != Some("PENDING_APPLY") {
        return Err(CompletionError::NotPendingApply);
    }

    // Full authority CAS (design §3.4): generation + active pointer must still name this row.
    let ns: Option<(i64, Option<Vec<u8>>, String)> = sqlx::query_as(
        "SELECT delivery_generation, active_delivery_reservation_id, mode FROM node_state \
         WHERE fiscal_number = ?",
    )
    .bind(&fiscal_number)
    .fetch_optional(&mut **tx)
    .await
    .map_err(CompletionError::Db)?;
    let (cur_gen, active_ptr, cur_mode) = ns.ok_or(CompletionError::NodeStateMissing)?;
    if authed_gen != Some(cur_gen) || active_ptr.as_deref() != Some(&reservation_id[..]) {
        return Err(CompletionError::StaleAuthority);
    }
    let doc_id_arr: [u8; 16] = doc_id_blob
        .as_slice()
        .try_into()
        .map_err(|_| CompletionError::Db(sqlx::Error::Decode("document_id != 16 bytes".into())))?;
    Ok(HeldAuthority {
        fiscal_number,
        doc_id: DocumentId::from_bytes(doc_id_arr),
        node_effect,
        cur_mode,
    })
}

/// The last step of every completion of a hold, its document already out of `Sending`: the
/// reservation `APPLIED`, the active pointer cleared, the register out of the stop.
async fn release_held(
    tx: &mut WriteTxConn<'_>,
    reservation_id: ReservationId,
    held: HeldAuthority,
) -> Result<ModeTarget, CompletionError> {
    let HeldAuthority {
        fiscal_number,
        cur_mode,
        ..
    } = held;
    // Mark APPLIED + clear the active pointer (the sole pointer-clearing branch).
    let applied_rows = sqlx::query(
        "UPDATE delivery_reservation SET apply_state = 'APPLIED' \
         WHERE reservation_id = ? AND apply_state = 'PENDING_APPLY'",
    )
    .bind(&reservation_id[..])
    .execute(&mut **tx)
    .await
    .map_err(CompletionError::Db)?
    .rows_affected();
    if applied_rows != 1 {
        return Err(CompletionError::NotPendingApply);
    }
    sqlx::query(
        "UPDATE node_state SET active_delivery_reservation_id = NULL WHERE fiscal_number = ?",
    )
    .bind(&fiscal_number)
    .execute(&mut **tx)
    .await
    .map_err(CompletionError::Db)?;

    // Verified mode target, per the held-halt mode (B5, §4.2):
    //   - STOP_MODE hold → GOING_ONLINE iff an active drain must finish, else ONLINE (unchanged);
    //   - BLOCKED hold (offline `-11`, over the 168h ceiling) → STAYS BLOCKED. Completion resolves
    //     the held doc + clears the fence, but the over-ceiling node is NOT re-enabled here
    //     (INV-05 — offline is bounded; blindly flipping ONLINE would let it issue offline again).
    //     Un-blocking is a separate ceiling-recovery, not a side-effect of doc resolution.
    let mode_target = match cur_mode.as_str() {
        "BLOCKED" => ModeTarget::Blocked,
        "STOP_MODE" => {
            let active_session: Option<String> = sqlx::query_scalar(
                "SELECT state FROM offline_sessions \
                 WHERE fiscal_number = ? AND state IN ('OPENING','OPEN','DRAINING') LIMIT 1",
            )
            .bind(&fiscal_number)
            .fetch_optional(&mut **tx)
            .await
            .map_err(CompletionError::Db)?;
            if active_session.is_some() {
                ModeTarget::GoingOnline
            } else {
                ModeTarget::Online
            }
        }
        // The generation + active-pointer authority passed, but the node is in neither halt mode —
        // a racing reset left it inconsistent. Fail closed rather than APPLY under an unexpected
        // mode (roll the whole tx back).
        _ => return Err(CompletionError::NodeNotStopMode),
    };
    // The <held-mode> → target CAS must move exactly one row. The `WHERE mode = <cur_mode>` guard
    // (STOP_MODE or BLOCKED) means a 0-row CAS = the node left its held-halt concurrently — the
    // operator resolution is stale; roll the whole tx back rather than APPLYING under a surprise.
    let mode_rows =
        sqlx::query("UPDATE node_state SET mode = ? WHERE fiscal_number = ? AND mode = ?")
            .bind(mode_target.as_str())
            .bind(&fiscal_number)
            .bind(&cur_mode)
            .execute(&mut **tx)
            .await
            .map_err(CompletionError::Db)?
            .rows_affected();
    if mode_rows != 1 {
        return Err(CompletionError::NodeNotStopMode);
    }
    Ok(mode_target)
}

/// What [`refuse_held_tx`] left behind.
pub(crate) struct HeldRefused {
    pub(crate) mode_target: ModeTarget,
    /// The offline documents the register sold over the refused one, still undelivered
    /// (`(document_id, lnd)`, in `lnd` order).
    pub(crate) undelivered_tail: Vec<(DocumentId, i64)>,
}

/// A held ONLINE document the tax service has definitely refused, before it was numbered, on the
/// resolver's own resend: `Sending -> Rejected` by [`doc_from_sending`], the same move a definite
/// refusal of a FIRST send makes ([`apply_outcome`]), and the register released as by any
/// completion of a hold. The seed is not touched: the document never moved it.
///
/// [`apply_outcome`] itself cannot run here: it routes the EVIDENCE of the reservation, which is the
/// first send's lost answer, immutable (migration 036), and holds. The verdict is the caller's
/// (`held_resolution`, a receipt refused behind our own code request); nothing else may call this.
pub(crate) async fn refuse_held_tx(
    tx: &mut WriteTxConn<'_>,
    reservation_id: ReservationId,
) -> Result<HeldRefused, CompletionError> {
    let held = held_authority(tx, reservation_id).await?;
    let (online, lnd): (bool, i64) = sqlx::query_as(
        "SELECT offline_fiscal_no IS NULL, lnd FROM fiscal_documents WHERE document_id = ?",
    )
    .bind(DbDocumentId(held.doc_id))
    .fetch_optional(&mut **tx)
    .await
    .map_err(CompletionError::Db)?
    .ok_or(CompletionError::DocumentMissing)?;
    if !online {
        return Err(CompletionError::OriginMismatch);
    }
    let undelivered_tail = undelivered_tail_over(tx, &held.fiscal_number, lnd).await?;
    doc_from_sending(tx, held.doc_id, DocState::Rejected)
        .await
        .map_err(completion_from_apply)?;
    Ok(HeldRefused {
        mode_target: release_held(tx, reservation_id, held).await?,
        undelivered_tail,
    })
}

/// CS-3 gap 4b — the OFFLINE OLA cohort of successors LATER than `this_lnd` in the same offline
/// session, on the caller's `WriteTxConn` (design §3.4, fork-safety rev2 §2.2). Reads only.
///
/// **Fork fence.** The later-successor read is TX-BOUND — the same `BEGIN IMMEDIATE` snapshot the
/// RESERVED write-lock already froze against concurrent drain writers (NEVER the pool-bound
/// `list_pending_for_session`). ALL rows are classified BEFORE any mutation: only a later
/// `OFFLINE_LOCAL_ACK` successor may be cancelled or kept to be delivered (it never left);
/// a `CANCELLED` / `ABORTED` successor is dead and ignored; a `SENDING` successor is in-flight; a
/// pre-OLA `PREPARED` / `SIGNED` / `ENCRYPTED` successor is a structural breach; anything else is
/// ISSUED (advanced the local MAC seed at OLA — `OFFLINE_ISSUED_STATES`) and rewinding this
/// predecessor would fork the chain. Each of those fails the completion closed, mutating nothing
/// (a late `Err` still rolls the whole tx back). Returns the `(document_id, lnd)` list for the
/// caller's P4 audit.
async fn undelivered_successors(
    tx: &mut WriteTxConn<'_>,
    fiscal_number: &str,
    offline_session_id: &[u8],
    this_lnd: i64,
) -> Result<Vec<(DocumentId, i64)>, CompletionError> {
    // C2 — tx-bound later-successor read (same snapshot as the RESERVED lock).
    let rows: Vec<(Vec<u8>, String, i64)> = sqlx::query_as(
        "SELECT document_id, state, lnd FROM fiscal_documents \
         WHERE fiscal_number = ? AND offline_session_id = ? AND lnd > ? ORDER BY lnd ASC",
    )
    .bind(fiscal_number)
    .bind(offline_session_id)
    .bind(this_lnd)
    .fetch_all(&mut **tx)
    .await
    .map_err(CompletionError::Db)?;

    // C3 — classify ALL rows first (fork fence); never mutate mid-scan.
    let mut undelivered: Vec<(DocumentId, i64)> = Vec::new();
    for (id_blob, state, lnd) in &rows {
        let arr: [u8; 16] = id_blob.as_slice().try_into().map_err(|_| {
            CompletionError::Db(sqlx::Error::Decode(
                "successor document_id != 16 bytes".into(),
            ))
        })?;
        let id = DocumentId::from_bytes(arr);
        let id_hex = hex_lower_bytes(id_blob);
        match state.as_str() {
            "OFFLINE_LOCAL_ACK" => undelivered.push((id, *lnd)),
            // Dead / non-issued — not a live fork, ignore.
            "CANCELLED" | "ABORTED" => {}
            // Mid-wire on the online ladder.
            "SENDING" => return Err(CompletionError::LaterSuccessorInFlight(id_hex)),
            // Pre-OLA staging cannot legitimately exist for a committed offline cohort.
            "PREPARED" | "SIGNED" | "ENCRYPTED" => {
                return Err(CompletionError::LaterSuccessorInvalidState(
                    id_hex,
                    state.clone(),
                ))
            }
            // Everything else (SENT / KVT1 / KVT2 / ERROR_RETRYABLE / REJECTED / RMR / ACK / any
            // unknown) is ISSUED or unrecognised → fork guard.
            _ => {
                return Err(CompletionError::LaterSuccessorIssued(
                    id_hex,
                    *lnd,
                    state.clone(),
                ))
            }
        }
    }

    Ok(undelivered)
}

/// The offline documents the register sold over the ONLINE document of `doc_lnd` while its answer
/// was lost (bd `PRRO_GATE-hdgz`): [`undelivered_successors`] in the register's live offline
/// session; empty with no live session, or nothing issued in it. Reads only.
async fn undelivered_tail_over(
    tx: &mut WriteTxConn<'_>,
    fiscal_number: &str,
    doc_lnd: i64,
) -> Result<Vec<(DocumentId, i64)>, CompletionError> {
    let live: Option<Vec<u8>> = sqlx::query_scalar(
        "SELECT offline_session_id FROM offline_sessions \
         WHERE fiscal_number = ? AND state IN ('OPENING','OPEN','DRAINING') LIMIT 1",
    )
    .bind(fiscal_number)
    .fetch_optional(&mut **tx)
    .await
    .map_err(CompletionError::Db)?;
    match live {
        Some(session) => undelivered_successors(tx, fiscal_number, &session, doc_lnd).await,
        None => Ok(Vec::new()),
    }
}

/// May an online document whose `previous_hash` is no longer the node's seed still be sent again:
/// everything after it is [`undelivered_tail_over`] it, that tail starts from the document's own
/// `previous_hash` and ends at the seed, and no byte of it has ever left (no delivery reservation
/// with `call_started_at`). Then what the tax service holds is still what stood before the document.
async fn only_an_undelivered_tail_stands_over(
    tx: &mut WriteTxConn<'_>,
    document_id: &[u8],
    previous_hash: Option<&[u8]>,
    node_seed: Option<&[u8]>,
) -> sqlx::Result<bool> {
    let (fiscal_number, doc_lnd): (String, i64) =
        sqlx::query_as("SELECT fiscal_number, lnd FROM fiscal_documents WHERE document_id = ?")
            .bind(document_id)
            .fetch_one(&mut **tx)
            .await?;
    let tail = match undelivered_tail_over(tx, &fiscal_number, doc_lnd).await {
        Ok(tail) => tail,
        Err(CompletionError::Db(e)) => return Err(e),
        // Something after the document is neither undelivered nor dead.
        Err(_) => return Ok(false),
    };
    let mut starts_from = None;
    let mut ends_at = None;
    for (id, _) in &tail {
        let (previous, own, has_left): (Option<Vec<u8>>, Option<Vec<u8>>, bool) = sqlx::query_as(
            "SELECT previous_hash, unsigned_xml_sha256, \
                    EXISTS(SELECT 1 FROM delivery_reservation r \
                            WHERE r.document_id = fiscal_documents.document_id \
                              AND r.call_started_at IS NOT NULL) \
             FROM fiscal_documents WHERE document_id = ?",
        )
        .bind(DbDocumentId(*id))
        .fetch_one(&mut **tx)
        .await?;
        if has_left {
            return Ok(false);
        }
        starts_from.get_or_insert(previous);
        ends_at = own;
    }
    Ok(
        starts_from.is_some_and(|root| root.as_deref() == previous_hash)
            && ends_at.as_deref() == node_seed,
    )
}

/// CS-3 gap 4b — cancel every one of [`undelivered_successors`] (the sole
/// `(OfflineLocalAck, Cancelled)` edge), each CAS asserted `Applied` (the in-tx TOCTOU re-check).
async fn cancel_successors(
    tx: &mut WriteTxConn<'_>,
    successors: &[(DocumentId, i64)],
) -> Result<(), CompletionError> {
    use crate::db::repositories::fiscal_documents::{transition_state, TransitionOutcome};
    for (id, _lnd) in successors {
        let outcome = transition_state(tx, *id, DocState::OfflineLocalAck, DocState::Cancelled)
            .await
            .map_err(CompletionError::Db)?;
        if outcome != TransitionOutcome::Applied {
            return Err(CompletionError::DocTransitionFailed(outcome));
        }
    }
    Ok(())
}

/// Lowercase-hex a byte slice (for typed-error document ids). Local — avoids a repo→service
/// dependency on `write_path::types::hex_encode_lower`.
fn hex_lower_bytes(bytes: &[u8]) -> String {
    let mut s = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        s.push_str(&format!("{b:02x}"));
    }
    s
}

/// Mark the document of a "not accepted" ruling, online or offline, as ruled out by a person
/// (`fiscal_documents::is_ruled_out`) — the only writer of `chain_superseded_at`, always beside
/// [`doc_to_rmr`] in the ruling's transaction. Set once.
async fn mark_ruled_out(
    tx: &mut WriteTxConn<'_>,
    doc_id: DocumentId,
) -> Result<(), CompletionError> {
    sqlx::query(
        "UPDATE fiscal_documents SET chain_superseded_at = datetime('now') \
         WHERE document_id = ? AND chain_superseded_at IS NULL",
    )
    .bind(DbDocumentId(doc_id))
    .execute(&mut **tx)
    .await
    .map_err(CompletionError::Db)?;
    Ok(())
}

/// Move a `Sending` document to `RequiresManualReconciliation` (the operator manual/terminal edge,
/// design §3.4). Any non-`Applied` outcome (wrong from-state / missing) surfaces as an error so the
/// whole completion rolls back.
async fn doc_to_rmr(tx: &mut WriteTxConn<'_>, doc_id: DocumentId) -> Result<(), CompletionError> {
    use crate::db::repositories::fiscal_documents::{transition_state, TransitionOutcome};
    let outcome = transition_state(
        tx,
        doc_id,
        DocState::Sending,
        DocState::RequiresManualReconciliation,
    )
    .await
    .map_err(CompletionError::Db)?;
    match outcome {
        TransitionOutcome::Applied => Ok(()),
        other => Err(CompletionError::DocTransitionFailed(other)),
    }
}

/// Map an [`ApplyError`] from a shared adapter (`fd_set_server_fiscal_no` / `node_advance_seed`)
/// into the corresponding [`CompletionError`].
fn completion_from_apply(e: ApplyError) -> CompletionError {
    match e {
        ApplyError::DocumentMissing => CompletionError::DocumentMissing,
        ApplyError::NodeStateMissing => CompletionError::NodeStateMissing,
        ApplyError::DocTransitionFailed(o) => CompletionError::DocTransitionFailed(o),
        ApplyError::Db(db) => CompletionError::Db(db),
        // The adapters + `doc_from_sending` only ever produce the four above.
        other => CompletionError::Db(sqlx::Error::Decode(format!("unexpected: {other}").into())),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The resting hold of the operator's resend is the resolver's transient hold without its
    /// class clause, word for word: the two relations cannot drift apart.
    #[test]
    fn the_resting_hold_is_the_transient_hold_without_its_class() {
        let class_clause = concat!("AND ", waits_for_the_tax_service_sql!(), " ");
        assert_eq!(
            HELD_TRANSIENT_HOLD_FROM_WHERE.matches(class_clause).count(),
            1
        );
        assert_eq!(
            HELD_TRANSIENT_HOLD_FROM_WHERE.replace(class_clause, ""),
            RESTING_HOLD_FROM_WHERE
        );
    }

    /// Each authority's limits and actor: the resolver's are its constants; the operator has no
    /// cap and the resolver's gap.
    #[test]
    fn each_authority_carries_its_own_limits() {
        use crate::services::reconciliation::held_resolution::{
            HELD_RESEND_MAX_WIRE_ATTEMPTS, HELD_RESEND_MIN_GAP_SECS, HELD_RESOLVER_ACTOR,
        };
        let resolver = ResendAuthority::held_resolver();
        assert_eq!(
            resolver.max_wire_attempts(),
            Some(HELD_RESEND_MAX_WIRE_ATTEMPTS)
        );
        assert_eq!(resolver.min_gap_secs(), HELD_RESEND_MIN_GAP_SECS);
        assert_eq!(resolver.actor(), Some(HELD_RESOLVER_ACTOR));
        let operator = ResendAuthority::operator(Some("admin_ui"));
        assert_eq!(operator.max_wire_attempts(), None);
        assert_eq!(operator.min_gap_secs(), HELD_RESEND_MIN_GAP_SECS);
        assert_eq!(operator.actor(), Some("admin_ui"));
        assert_eq!(ResendAuthority::operator(None).actor(), None);
    }
}
