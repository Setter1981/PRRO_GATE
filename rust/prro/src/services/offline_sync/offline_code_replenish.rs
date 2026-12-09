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
//! 3. Build the T=112 request XML via `t112::build_t112_request`.
//! 4. **Sign** the XML bytes (ATTACHED CAdES-BES) via `SigningContext` — the
//!    same provider seam the write-path's `stage_sign` uses; injected in the
//!    service constructor, NOT constructed inline.
//! 5. **Outside any DB transaction**: call `channel.ask_offline_codes`.
//! 6. On DPS success, in **ONE `with_immediate` envelope**:
//!    `insert_dps_codes_tx` + `update_last_known_xml_sha_tx` to sha256 of the
//!    request XML bytes.
//!    (C-i live proof 2026-07-07: DPS chain tip econtent == our request XML
//!    verbatim; sha256 confirmed against the cabinet.)
//! 7. On DPS server reject: NO persist, NO seed advance, typed error surfaced.
//!    On ambiguous transport error/timeout: NO retry, NO persist (see the
//!    UNRESOLVED note at the ambiguous arm in `replenish` — the *behaviour* is
//!    settled; what a lost response COSTS on the DPS side is NOT).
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

use crate::app::App;
use crate::crypto::errors::CryptoError;
use crate::crypto::provider::SignCmsRequest;
use crate::db::models::enums::Severity;
use crate::db::repositories::{
    audit_log, chain_seed_transitions, delivery_reservation, node_state, offline_sessions,
};
use crate::db::tx::with_immediate;
use crate::services::write_path::stage_sign::SigningContext;
use crate::transports::dps::channel::DpsChannel;
use crate::transports::dps::dto::{CheckEnvelope, DpsCheckType};
use crate::transports::dps::error::DpsError;
use crate::transports::dps::t112;
use crate::transports::dps::t112::T112Error;

// ── Public types ────────────────────────────────────────────────────────────

/// Audit event written when the tax service accepted a code request and the codes were stored.
/// Written on the `node_state` entity of the register, in the SAME transaction that stores the
/// codes, advances the chain seed and writes the `chain_seed_transitions` witness — so the row
/// exists exactly when the codes do. Payload carries counts only, never a code.
pub const EVENT_CODES_RECEIVED: &str = "OFFLINE_CODES_RECEIVED";
/// The tax service answered the code request with a refusal: nothing stored, seed unchanged.
pub const EVENT_CODES_REQUEST_REFUSED: &str = "OFFLINE_CODES_REQUEST_REFUSED";
/// No answer after the request was sent: whether the tax service processed it is unknown.
pub const EVENT_CODES_REQUEST_AMBIGUOUS: &str = "OFFLINE_CODES_REQUEST_AMBIGUOUS";

/// Record a code request the tax service did not accept, on the register's `node_state`
/// entity. A plain append: these paths store nothing, so there is no transaction to join.
/// A failed append is logged and does NOT change the returned error — callers (the automatic
/// request's stop logic) classify on that error, and a refusal must not turn into a local
/// failure because its evidence row could not be written.
async fn record_unaccepted(
    pool: &sqlx::SqlitePool,
    fiscal_number: &str,
    event_type: &str,
    severity: Severity,
    payload: serde_json::Value,
) {
    if let Err(error) = audit_log::append(
        pool,
        "node_state",
        fiscal_number,
        event_type,
        severity,
        None,
        Some(&payload.to_string()),
    )
    .await
    {
        tracing::warn!(
            fiscal_number,
            event_type,
            %error,
            "could not record {event_type} for register {fiscal_number}"
        );
    }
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
    /// DPS returned a server-level error (`status < 0`).  NO codes were
    /// persisted; seed UNCHANGED.
    DpsServer { code: i32, message: String },
    /// Ambiguous wire/transport error (timeout, connection refused, etc.).
    /// NO codes persisted; seed UNCHANGED; NO retry (T=112 is
    /// non-idempotent server-side — see module docs).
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
    /// * `size` — codes to request (0 → `T112Build` error; >2000 → clamped)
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

        // ── Step 2: read chain tip ────────────────────────────────────────
        let pool = app.db();
        let ns = node_state::get(pool, fiscal_number)
            .await
            .map_err(ReplenishError::Db)?
            .ok_or(ReplenishError::NodeStateMissing)?;
        let mac_hex: String = match ns.last_known_unsigned_xml_sha256 {
            None => String::new(),
            Some(arr) => arr.iter().map(|b| format!("{b:02x}")).collect(),
        };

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
        if delivery_reservation::fn_fence_active_pool(pool, fiscal_number)
            .await
            .map_err(ReplenishError::Db)?
        {
            return Err(ReplenishError::FenceActive {
                fiscal_number: fiscal_number.to_string(),
            });
        }

        // ── Step 3: build T=112 request XML ──────────────────────────────
        let request = t112::build_t112_request(
            fiscal_number,
            tn,
            di,
            size,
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

        let codes_resp = match dps.ask_offline_codes(envelope).await {
            Ok(r) => r,
            Err(DpsError::Server { code, message }) => {
                // Step 7 (server reject): NO persist, NO seed advance.
                record_unaccepted(
                    pool,
                    fiscal_number,
                    EVENT_CODES_REQUEST_REFUSED,
                    Severity::Warning,
                    serde_json::json!({
                        "fiscal_number": fiscal_number,
                        "dps_code": code,
                        "dps_message": message,
                        "requested_by": requested_by.as_str(),
                    }),
                )
                .await;
                return Err(ReplenishError::DpsServer { code, message });
            }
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
                // Note for whoever fixes it: DO NOT add a write here. It looked
                // like this arm had to capture `sha256(request.xml)` (which IS
                // `Hs`) before dropping the request — but `Hs` is NOT lost.
                // DPS names it in the `store` field of the `-12`, and that
                // message is persisted verbatim by the very attempt that creates
                // the hold: `stage_send` → `AttemptCompletion.error_message` →
                // `transport_trace` (160 bytes live, against a 512-byte cap, so
                // never truncated). The fix belongs in guard-B — accept a seed
                // CORROBORATED by that recorded `store`, in addition to
                // `active_chain_tip`. An unrelated seed still fails closed.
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
                    }),
                )
                .await;
                return Err(ReplenishError::DpsTransport(error));
            }
        };

        // ── Step 6: compute new chain seed ────────────────────────────────
        // C-i live proof (2026-07-07): DPS chain tip econtent == our request
        // XML verbatim; sha256 confirmed against the DPS cabinet.
        let new_seed: [u8; 32] = Sha256::digest(request.xml.as_bytes()).into();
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
        .map_err(ReplenishError::Internal)?;

        Ok(ReplenishSummary {
            codes_received,
            inserted: inserted_summary.inserted,
            deduped: inserted_summary.deduped,
            new_seed_hex,
            request_xml: request.xml,
        })
    }
}
