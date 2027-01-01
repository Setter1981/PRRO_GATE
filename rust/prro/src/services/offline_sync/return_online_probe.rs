//! M3b W8 — return-online detection probe.
//!
//! Periodic background task that, when node mode is `Offline`,
//! calls a lightweight read-only DPS probe (`status_rro`) to
//! detect that DPS is reachable AND may take the FN's documents
//! (hard line 1 below).  On success: flips `node_state.mode` from `Offline` to
//! `GoingOnline`.  W9 backlog drain owns the subsequent
//! `GoingOnline → Online` transition.
//!
//! ## Design freeze
//!
//! See `docs/superpowers/specs/2026-05-16-m3b-w8-return-online-probe.md`
//! for the full operator-pinned design.  Six hard lines this
//! module enforces:
//!
//!   1. DPS answered, and either `StatusSnapshot::online == true`,
//!      or `online == false` while DPS holds THIS register's own
//!      live offline session: the FN's `OPEN` session has its
//!      BEGIN in a state that means DPS took it (`SENT` / `KVT1` /
//!      `KVT2` / `ACK`).  From a session's BEGIN until its END DPS
//!      reports the register as not online (live experiment E19,
//!      `docs/dps_protocol/LIVE_SERVER_BEHAVIOUR.md`), and an
//!      interrupted drain (`drain_interrupt`) leaves exactly that
//!      state: the way back is to go on delivering that session.
//!      Any other `online == false` (the BEGIN never delivered or
//!      dead, no BEGIN, no live session) is a failure: the session
//!      held there is not ours and a drain would be refused.
//!      (Until 2026-12-22 `online == true` was the only success.)
//!   2. `open_shift` / `last_signer` are AUDIT FIELDS ONLY.
//!   3. `Offline → GoingOnline` only inside `with_immediate`, from
//!      `OFFLINE` alone ([`go_online_tx`], shared with a person's
//!      "go online"), under the register's write lease taken AFTER
//!      the wire call: a document in progress is never moved under.
//!   4. `GoingOnline + success → no DB write, no audit row`.
//!   5. `Online → skip BEFORE the DPS wire call`.
//!   6. Single tokio task for all FNs, `MissedTickBehavior::Skip`,
//!      `select!` over `interval.tick()` + `shutdown.recv()` with
//!      shutdown branch ALWAYS winning (no panic, no dangling tx).
//!
//! ## DPS surface choice: `statusRro` (not `ping`)
//!
//! The probe calls `DpsChannel::status_rro`, NOT
//! `DpsChannel::ping`.  Rationale (per design freeze §10 +
//! memory `m3b-w8-review-criteria` axis 6): `statusRro` is a
//! read-only surface that returns the full [`StatusSnapshot`]
//! shape — `online`, `open_shift`, `last_signer`.  Of these only
//! `online` takes part in the success predicate (operator hard
//! line 1); `open_shift` and `last_signer` are
//! AUDIT FIELDS ONLY (operator hard line 2) and are recorded
//! verbatim in `RETURN_ONLINE_PROBE_SUCCESS` /
//! `RETURN_ONLINE_PROBE_FAILED` payloads for forensics.  `ping`
//! was the lighter alternative but does not carry the snapshot
//! fields, so it cannot satisfy hard line 2.  Future
//! maintainers tempted to switch to the cheaper call must
//! preserve the snapshot fields in the audit (or re-pin hard
//! line 2 with the operator).
//!
//! ## Invariant preservation
//!
//! - **I1** (no foreign IO inside SQLite write tx): probe's
//!   `status_rro` DPS call happens OUTSIDE any `with_immediate`
//!   envelope.  The success-path mode flip is one short envelope;
//!   the wire call is in its own pool-bound phase.  The read of the
//!   session and its BEGIN (`online == false` only) is a short
//!   envelope of its own, AFTER the wire call.
//! - **I8** (state-machine correctness): only the
//!   `Offline → GoingOnline` edge is written; `GoingOnline →
//!   Online` is W9's responsibility.  CAS WHERE clause prevents
//!   spurious writes on concurrent mode changes.
//! - **I9** (graceful shutdown): `tokio::select!` with `biased`
//!   priority on the shutdown branch ensures shutdown wins cleanly
//!   even if `interval.tick()` is ready at the same poll.  A look
//!   waiting for a register's lease waits as long as its document
//!   takes (the supervisor's grace is the bound at a stop), holding
//!   nothing meanwhile.

use std::sync::Arc;
use std::time::Duration;

use sqlx::SqlitePool;
use tokio::sync::watch;
use tokio::task::JoinHandle;
use tokio::time::MissedTickBehavior;

use crate::cashier_keys::Lease;
use crate::db::models::enums::{DocState, NodeMode, Severity};
use crate::db::models::ids::OfflineSessionId;
use crate::db::repositories::{audit_log, node_state, offline_sessions};
use crate::db::tx::with_immediate;
use crate::services::time_budget::SystemClock;
use crate::services::write_path::inline::session_begin_state_tx;
use crate::services::write_path::types::hex_encode_lower as hex_lower;
use crate::transports::dps::channel::DpsChannel;
use crate::transports::dps::dto::CheckSignBlob;
use crate::transports::dps::error::{AuthorizationKind, DpsError};
use crate::App;

use super::going_online::{go_online_tx, Entrance, GoingOnline};
use super::offline_hold::AskAgain;

/// The tax service took the document: its send was answered (`Sending → Sent`) and nothing since
/// said otherwise. The states of the "submitted" cohort of
/// `fiscal_documents::last_submitted_server_fiscal_no`.
pub(crate) fn tax_service_took(state: DocState) -> bool {
    matches!(
        state,
        DocState::Sent | DocState::Kvt1 | DocState::Kvt2 | DocState::Ack
    )
}

/// The register's own live offline session the tax service holds (hard line 1): its `OPEN`
/// session — the only live state a register in `OFFLINE` has — when the tax service took that
/// session's BEGIN, found the way the write path finds it ([`session_begin_state_tx`]). `None`:
/// no such session. Reads only, in a short transaction of its own; no wire call here.
async fn own_session_at_tax_service(
    pool: &SqlitePool,
    fiscal_number: &str,
) -> anyhow::Result<Option<OfflineSessionId>> {
    let fn_owned = fiscal_number.to_string();
    with_immediate(pool, move |tx| {
        Box::pin(async move {
            let Some(session_id) =
                offline_sessions::current_active_session_id_tx(tx, &fn_owned).await?
            else {
                return Ok::<_, anyhow::Error>(None);
            };
            let begin = session_begin_state_tx(tx, &fn_owned, session_id).await?;
            Ok(begin.is_some_and(tax_service_took).then_some(session_id))
        })
    })
    .await
}

/// Stable string taxonomy for [`DpsError`] variants, embedded in
/// `RETURN_ONLINE_PROBE_FAILED` audit payloads under the
/// `dps_error_class` key.  Stable means: contract-grade — callers
/// (audit log consumers, dashboards, alert rules) can match exact
/// strings without parsing Debug repr.  Any future variant MUST
/// extend this match arm.
fn dps_error_class(err: &DpsError) -> &'static str {
    match err {
        DpsError::Transport(_) | DpsError::NeverLeft(_) => "Transport",
        // CS-3 Slice A′: distinct per-variant audit class (this fn is a forensic string
        // key, not routing/CHECK-constrained — the doc invites extension). Behaviour is
        // unaffected; probe-failure audit payloads gain an accurate "RemoteStatus" label
        // distinguishing gRPC auth-rejection from genuine transport absence.
        DpsError::RemoteStatus { .. } => "RemoteStatus",
        // CS-3 Slice A: distinct per-variant audit class (this fn is a forensic string
        // key, not routing/CHECK-constrained — the doc invites extension). Behaviour is
        // unaffected; only the probe-failure audit payload gains an accurate `-4` label.
        DpsError::Indeterminate { .. } => "Indeterminate",
        DpsError::Authorization { .. } => "Authorization",
        DpsError::Decode(_) => "Decode",
        DpsError::Server { .. } => "Server",
        DpsError::NotFound => "NotFound",
        DpsError::ServerFiscalIdMismatch { .. } => "ServerFiscalIdMismatch",
        DpsError::QueryNotSupported(_) => "QueryNotSupported",
        DpsError::Internal(_) => "Internal",
    }
}

/// Sub-classification key for [`DpsError::Authorization`], emitted
/// alongside `dps_error_class = "Authorization"` so consumers can
/// route `DocumentReject` vs `FiscalNumberNotRegistered` without
/// re-parsing.  `None` for all other variants.
fn authorization_kind_class(err: &DpsError) -> Option<&'static str> {
    match err {
        DpsError::Authorization { kind, .. } => Some(match kind {
            AuthorizationKind::DocumentReject => "DocumentReject",
            AuthorizationKind::FiscalNumberNotRegistered => "FiscalNumberNotRegistered",
        }),
        _ => None,
    }
}

/// One FN entry in the probe's iteration list.  Frozen at spawn —
/// the probe task iterates the same `Vec<ProbeSpec>` each tick.
/// FN add/remove dynamics require respawn (rare runtime event;
/// out of W8 scope).
#[derive(Debug, Clone)]
pub struct ProbeSpec {
    pub fiscal_number: String,
    pub fn_sign: CheckSignBlob,
}

/// W8b — runtime dependencies supplied by the composition root to
/// [`crate::App::spawn_return_online_probe`].  Carries only what the
/// App cannot derive from its own state:
///
///   - `dps` — the DPS wire channel, owned (`Arc<dyn DpsChannel>`)
///     so the spawned probe task can hold it `'static`.  Future
///     two-channel deployments will substitute an `Arc<dyn
///     DpsChannelRouter>` here without touching App boot semantics.
///   - `fn_signs` — per-FN signer blob, owned by value.  The App
///     method enumerates ALL configured FNs via
///     `fiscal_number_config::list_all` and joins each FN with this
///     map.  FNs present in `fiscal_number_config` but absent from
///     this map are NOT added to the probe loop's `Vec<ProbeSpec>`;
///     a `RETURN_ONLINE_PROBE_FN_SKIPPED_NO_SIGNER` WARN audit is
///     emitted instead, and other FNs continue.  Graceful skip
///     keeps the probe loop multi-FN-resilient against config drift
///     on a single FN.
///
/// Tick interval is NOT in this struct — the App method reads it
/// from `config.offline.clamped_probe_interval_seconds()` and emits
/// the WARN clamp-audit itself.  Production callers cannot pre-clamp
/// or override; the clamp + audit live under one App-owned seam.
///
/// `Vec<ProbeSpec>` is NOT in this struct — the App method enumerates
/// FNs and builds the spec list internally; callers cannot
/// pre-build it or skip enumeration.  This is what makes "enumerate
/// ALL configured FNs" a verifiable App-method property.
pub struct ReturnOnlineProbeDeps {
    pub dps: Arc<dyn DpsChannel>,
    pub fn_signs: std::collections::HashMap<String, CheckSignBlob>,
}

/// Outcome of one probe tick for one FN.  Used by the tick-level
/// API (`run_tick_for_fn`) — the spawn-loop wrapper discards
/// outcomes (audits are the durable artefact).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TickOutcome {
    /// Probe ran AND flipped mode `Offline → GoingOnline`.
    Success { fiscal_number: String },
    /// Probe ran but skipped — mode is not `Offline` so no work
    /// to do.  `reason` is typed for forensics.
    Skipped {
        fiscal_number: String,
        reason: SkipReason,
    },
    /// Probe ran AND failed — DPS error OR DPS reported
    /// `online == false` without holding this register's own
    /// session OR CAS missed.  Mode unchanged.
    Failed {
        fiscal_number: String,
        reason: FailureReason,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SkipReason {
    /// Mode is `Online` — probe skipped BEFORE wire call (hard line 5).
    NodeOnline,
    /// Mode is `GoingOnline` already — idempotent no-op (hard line 4).
    /// No DB write, no audit row.
    NodeAlreadyGoingOnline,
    /// Mode is `Blocked` / `StopMode` / `CryptoDegraded` /
    /// `GoingOffline` — out of W8 scope (W7b / W9 territory).
    NodeNotOfflineOrTransition,
    /// Mode is `Deregistered`: the tax service no longer holds the register, nothing is asked.
    RegisterDeregistered,
    /// `node_state` row missing — probe has no FN to act on.
    /// Bootstrap-time race; next tick will re-evaluate.
    NodeStateMissing,
    /// Sent offline by a command whose term still runs
    /// ([`super::offline_hold::probe_unless_held`]): nothing is asked.
    HeldOffline,
    /// bd `PRRO_GATE-e69` step 3 — mode is `Offline` but an unresolved delivery reservation
    /// rests (a drain hold under an interrupted drain): only the completion of that hold takes
    /// the register to `GoingOnline`. Skipped BEFORE the wire call, no audit row.
    DeliveryHeld,
    /// The tax service says the register is not registered
    /// (`registration_check::suspicion_stands`): only "registered" lets it return, and that is
    /// asked by the registration check. Skipped BEFORE the wire call, no audit row.
    RegistrationNotConfirmed,
}

/// Why a register in `mode` is passed by BEFORE the wire call (hard lines 4 and 5); `None` —
/// it is `Offline`.
pub(super) fn skip_unless_offline(mode: NodeMode) -> Option<SkipReason> {
    match mode {
        NodeMode::Offline => None,
        NodeMode::Online => Some(SkipReason::NodeOnline),
        NodeMode::GoingOnline => Some(SkipReason::NodeAlreadyGoingOnline),
        NodeMode::Blocked
        | NodeMode::StopMode
        | NodeMode::CryptoDegraded
        | NodeMode::GoingOffline => Some(SkipReason::NodeNotOfflineOrTransition),
        // Final: there is no register to return to.
        NodeMode::Deregistered => Some(SkipReason::RegisterDeregistered),
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FailureReason {
    /// DPS wire call returned `Err(DpsError)`.  Detailed class in
    /// audit payload `dps_error_class`.
    DpsError,
    /// DPS call succeeded but returned `StatusSnapshot { online:
    /// false, ... }`, and it holds no live session of this register
    /// (hard line 1).  Audit payload carries the full snapshot.
    DpsReportsOffline,
    /// Mode flip CAS missed — concurrent mode change after the
    /// step-1 read.  No-op + audit; next tick re-evaluates.
    CasMiss,
}

/// Single-tick probe for one FN.
///
/// Pool-bound.  Step sequence (operator hard lines pinned in
/// design freeze):
///
///   1. Read `node_state.mode` (pool-bound).  Skip if mode is not
///      `Offline` — `Online` / `GoingOnline` / etc each map to a
///      `SkipReason` typed variant.  This implements **hard line
///      5** (Online skip BEFORE wire call) + **hard line 4**
///      (GoingOnline idempotent no-op without write or audit).
///   2. Emit `RETURN_ONLINE_PROBE_ATTEMPT` audit (Info).
///   3. Call `dps.status_rro(fn_sign)` — OUTSIDE any
///      `with_immediate` envelope (I1).
///   4. Branch on result.  **Hard line 1**: success is
///      `Ok(StatusSnapshot { online: true, .. })`, or `online ==
///      false` while DPS holds this register's own live session
///      (`own_session_at_tax_service`, read here, after the wire
///      call); any other `online == false` and DPS errors → failure
///      path.
///      **Hard line 2**: `open_shift` and `last_signer` are
///      recorded in audit payload (success AND failure) but do
///      NOT participate in branching.
///   5. Success path: take the register's write lease (`lease`) and
///      only then flip `Offline → GoingOnline` in one
///      `with_immediate` ([`go_online_tx`], shared with a person's
///      "go online"; **hard line 3**), which reads the conditions
///      again — the lease waits for a document in progress as the
///      supervisor's other moves do, and the lease is released
///      before this returns.  In the same transaction the
///      `RETURN_ONLINE_PROBE_SUCCESS` audit: `dps_online` as
///      answered, `own_session_held_by_tax_service` — the session's
///      id when that was the way (`null` when DPS answered online).
///      Mode changed meanwhile → typed failure (`CasMiss`); a
///      delivery held or a hold written meanwhile → skipped, no row.
///
/// The hold of a command's term is judged BEFORE the question by its caller,
/// [`super::offline_hold::probe_unless_held`] — what the supervisor's loop runs — and again
/// by `hold`, under the lease, just before the move's transaction.
pub(crate) async fn look(
    pool: &SqlitePool,
    dps: &dyn DpsChannel,
    fiscal_number: &str,
    fn_sign: &CheckSignBlob,
    lease: Lease<'_>,
    hold: Option<AskAgain<'_>>,
) -> anyhow::Result<TickOutcome> {
    // ─── Step 1: read mode (pool-bound, BEFORE wire call) ───────
    let ns_pre = match node_state::get(pool, fiscal_number).await? {
        Some(ns) => ns,
        None => {
            return Ok(TickOutcome::Skipped {
                fiscal_number: fiscal_number.to_string(),
                reason: SkipReason::NodeStateMissing,
            });
        }
    };

    // Hard line 5 (`Online`) and hard line 4 (`GoingOnline`): skipped BEFORE the wire call, with
    // no write and no audit row (one per tick would be spam; re-probing adds nothing while the
    // W9 drain is in progress).
    if let Some(reason) = skip_unless_offline(ns_pre.mode) {
        return Ok(TickOutcome::Skipped {
            fiscal_number: fiscal_number.to_string(),
            reason,
        });
    }
    // bd `PRRO_GATE-e69` step 3 — an unresolved delivery reservation rests (a drain
    // hold under an interrupted drain): nothing but the completion takes such a register
    // to GOING_ONLINE, so the probe skips it BEFORE the wire call and writes no row (the
    // held resolver heals it once the tax service answers).
    if crate::db::repositories::delivery_reservation::fn_fence_active_pool(pool, fiscal_number)
        .await?
    {
        return Ok(TickOutcome::Skipped {
            fiscal_number: fiscal_number.to_string(),
            reason: SkipReason::DeliveryHeld,
        });
    }
    // A suspicion about the registration stands: the register works offline until the tax service
    // says "registered", whatever this probe would be answered.
    if crate::services::registration_check::suspicion_stands(pool, fiscal_number).await? {
        return Ok(TickOutcome::Skipped {
            fiscal_number: fiscal_number.to_string(),
            reason: SkipReason::RegistrationNotConfirmed,
        });
    }

    // ─── Step 2: ATTEMPT audit ──────────────────────────────────
    let payload_attempt = serde_json::json!({
        "fiscal_number": fiscal_number,
        "observed_mode_pre": ns_pre.mode.as_str(),
        "tick_at": chrono::Utc::now().to_rfc3339(),
    });
    audit_log::append(
        pool,
        "node_state",
        fiscal_number,
        "RETURN_ONLINE_PROBE_ATTEMPT",
        Severity::Info,
        None,
        Some(&payload_attempt.to_string()),
    )
    .await?;

    // ─── Step 3: DPS wire call (OUTSIDE with_immediate; I1) ─────
    let probe_result: Result<crate::transports::dps::dto::StatusSnapshot, DpsError> =
        dps.status_rro(fn_sign).await;

    let snapshot = match probe_result {
        Ok(s) => s,
        Err(err) => {
            // Failure: emit audit + return.  Mode unchanged.
            // `dps_error_class` is a stable string taxonomy (NOT
            // Debug repr) so audit consumers can match exact
            // variants without parsing.  See `dps_error_class()`
            // helper at module top.
            let mut payload_failed = serde_json::json!({
                "fiscal_number": fiscal_number,
                "observed_mode_pre": ns_pre.mode.as_str(),
                "dps_error_class": dps_error_class(&err),
                "dps_error_detail": format!("{err}"),
                "reason": "dps_error",
            });
            if let Some(kind) = authorization_kind_class(&err) {
                payload_failed["authorization_kind"] = serde_json::json!(kind);
            }
            audit_log::append(
                pool,
                "node_state",
                fiscal_number,
                "RETURN_ONLINE_PROBE_FAILED",
                Severity::Warning,
                None,
                Some(&payload_failed.to_string()),
            )
            .await?;
            return Ok(TickOutcome::Failed {
                fiscal_number: fiscal_number.to_string(),
                reason: FailureReason::DpsError,
            });
        }
    };

    // ─── Step 4: success predicate (hard line 1: online, or not online
    //     because DPS holds this register's own live session) ─────────
    let own_session = if snapshot.online {
        None
    } else {
        own_session_at_tax_service(pool, fiscal_number).await?
    };
    if !snapshot.online && own_session.is_none() {
        // open_shift / last_signer recorded for forensics (hard
        // line 2 — audit only, not branch condition).
        let payload_failed = serde_json::json!({
            "fiscal_number": fiscal_number,
            "observed_mode_pre": ns_pre.mode.as_str(),
            "dps_snapshot": {
                "open_shift": snapshot.open_shift,
                "online": snapshot.online,
                "last_signer": snapshot.last_signer,
            },
            "reason": "dps_reports_offline",
        });
        audit_log::append(
            pool,
            "node_state",
            fiscal_number,
            "RETURN_ONLINE_PROBE_FAILED",
            Severity::Warning,
            None,
            Some(&payload_failed.to_string()),
        )
        .await?;
        return Ok(TickOutcome::Failed {
            fiscal_number: fiscal_number.to_string(),
            reason: FailureReason::DpsReportsOffline,
        });
    }

    // ─── Step 5: the move and its SUCCESS row (hard line 3), under the
    //     register's lease: a document in progress ends first ─────────
    let payload_success = serde_json::json!({
        "fiscal_number": fiscal_number,
        "observed_mode_pre": ns_pre.mode.as_str(),
        "observed_mode_post": "GOING_ONLINE",
        "dps_open_shift": snapshot.open_shift,
        "dps_online": snapshot.online,
        "dps_last_signer": snapshot.last_signer,
        "own_session_held_by_tax_service":
            own_session.map(|id| hex_lower(id.as_bytes())),
    });
    let fn_owned = fiscal_number.to_string();
    let moved = {
        let _lease = lease.hold(fiscal_number).await;
        if let Some(hold) = hold {
            if hold.standing(pool, fiscal_number).await? {
                // As before the question: passed by, no row.
                return Ok(TickOutcome::Skipped {
                    fiscal_number: fiscal_number.to_string(),
                    reason: SkipReason::HeldOffline,
                });
            }
        }
        with_immediate(pool, move |tx| {
            Box::pin(async move {
                let entrance = Entrance::Probe {
                    payload: &payload_success,
                };
                go_online_tx(tx, &fn_owned, entrance).await
            })
        })
        .await?
    };
    match moved {
        GoingOnline::Moved => {
            return Ok(TickOutcome::Success {
                fiscal_number: fiscal_number.to_string(),
            });
        }
        // What the look before the question passes by without a row, found only now.
        GoingOnline::DeliveryHeld => {
            return Ok(TickOutcome::Skipped {
                fiscal_number: fiscal_number.to_string(),
                reason: SkipReason::DeliveryHeld,
            });
        }
        GoingOnline::RegistrationNotConfirmed => {
            return Ok(TickOutcome::Skipped {
                fiscal_number: fiscal_number.to_string(),
                reason: SkipReason::RegistrationNotConfirmed,
            });
        }
        GoingOnline::NotOffline => {}
    }
    // CAS miss — mode flipped under us between step-1 read
    // and step-5 write.  Concurrent W4-W6 offline session
    // machinery or W9 drain may have moved the node mode.
    // Emit a FAILED audit with reason `cas_miss` so operator
    // can correlate; mode is whatever the concurrent writer
    // left it.
    let payload_cas_miss = serde_json::json!({
        "fiscal_number": fiscal_number,
        "observed_mode_pre": ns_pre.mode.as_str(),
        "dps_snapshot": {
            "open_shift": snapshot.open_shift,
            "online": snapshot.online,
            "last_signer": snapshot.last_signer,
        },
        "reason": "cas_miss_concurrent_mode_change",
    });
    audit_log::append(
        pool,
        "node_state",
        fiscal_number,
        "RETURN_ONLINE_PROBE_FAILED",
        Severity::Warning,
        None,
        Some(&payload_cas_miss.to_string()),
    )
    .await?;
    Ok(TickOutcome::Failed {
        fiscal_number: fiscal_number.to_string(),
        reason: FailureReason::CasMiss,
    })
}

/// [`look`] for integration tests that run nothing else on the register: no lease is taken, and
/// no hold is judged before the question.
#[cfg(any(test, feature = "test-support"))]
pub async fn run_tick_for_fn(
    pool: &SqlitePool,
    dps: &dyn DpsChannel,
    fiscal_number: &str,
    fn_sign: &CheckSignBlob,
) -> anyhow::Result<TickOutcome> {
    look(pool, dps, fiscal_number, fn_sign, Lease::Held, None).await
}

/// Spawn the single-task probe loop for a fixed set of FNs.
///
/// Operator hard line 6 implementation: ONE tokio task iterates
/// `fns` each tick.  `tokio::time::interval` with
/// `MissedTickBehavior::Skip` — long DPS calls do NOT queue up
/// missed ticks.  `tokio::select!` with `biased` priority on the
/// shutdown branch — shutdown ALWAYS wins cleanly even if a tick
/// is ready at the same poll moment.
///
/// Per-FN tick failures are non-fatal — [`look`] returns
/// `Ok(TickOutcome::Failed)` for operational failures and `Err(_)`
/// only for true infrastructure errors (DB unreachable etc.).  The
/// outer loop ignores per-FN errors after logging — operator
/// reviews via audit_log.
///
/// No register's lease is taken (tests over a bare pool); a service spawns
/// it by `App::spawn_return_online_probe`.
#[cfg(any(test, feature = "test-support"))]
pub fn spawn_probe_loop(
    pool: Arc<SqlitePool>,
    dps: Arc<dyn DpsChannel>,
    fns: Vec<ProbeSpec>,
    tick_interval: Duration,
    shutdown_rx: watch::Receiver<bool>,
) -> JoinHandle<()> {
    spawn_loop(pool, None, dps, fns, tick_interval, shutdown_rx)
}

/// [`spawn_probe_loop`]; with `app`, each move is made under the register's lease.
pub(crate) fn spawn_loop(
    pool: Arc<SqlitePool>,
    app: Option<App>,
    dps: Arc<dyn DpsChannel>,
    fns: Vec<ProbeSpec>,
    tick_interval: Duration,
    mut shutdown_rx: watch::Receiver<bool>,
) -> JoinHandle<()> {
    tokio::spawn(async move {
        let mut tick_iv = tokio::time::interval(tick_interval);
        tick_iv.set_missed_tick_behavior(MissedTickBehavior::Skip);
        // The first `tick().await` returns immediately — this is
        // tokio's well-known interval behaviour.  Caller treats
        // the first tick as a "boot probe"; if the operator wants
        // to defer the first probe by `tick_interval`, they can
        // sleep before calling spawn.
        loop {
            tokio::select! {
                biased;
                // Shutdown branch wins (operator hard line 6).
                changed = shutdown_rx.changed() => {
                    // `Err(_)` means the shutdown channel was
                    // dropped — treat as shutdown too.  `Ok(())`
                    // with value=true is the explicit shutdown
                    // signal.
                    if changed.is_err() || *shutdown_rx.borrow() {
                        tracing::info!("return_online_probe: shutdown received; task exiting");
                        return;
                    }
                }
                _ = tick_iv.tick() => {
                    for spec in &fns {
                        let hold = app.as_ref().map(|app| AskAgain {
                            deadlines: app.offline_holds(),
                            clock: &SystemClock,
                            mono: std::time::Instant::now(),
                            toggles: app.config().offline.enforcement_toggles(),
                        });
                        match look(
                            &pool,
                            dps.as_ref(),
                            &spec.fiscal_number,
                            &spec.fn_sign,
                            app.as_ref().map_or(Lease::Held, Lease::Take),
                            hold,
                        )
                        .await
                        {
                            Ok(_) => {}
                            Err(e) => {
                                // W8b: durable CRITICAL audit on tick
                                // infrastructure error (DB unreachable
                                // / audit insert failure inside
                                // `look`).  Operator MUST see
                                // a persistent record; tracing alone
                                // is not sufficient.  If the audit
                                // append itself fails (e.g. same DB
                                // issue that caused the tick Err),
                                // fall back to tracing::error! and
                                // continue — the loop ticks again on
                                // the next interval, and audit will
                                // succeed when the DB recovers.
                                tracing::error!(
                                    error = %e,
                                    fiscal_number = %spec.fiscal_number,
                                    "return_online_probe: tick error (DB or audit insert failure)"
                                );
                                let payload = serde_json::json!({
                                    "fiscal_number": &spec.fiscal_number,
                                    "error": format!("{e:#}"),
                                });
                                // W8b Round 1 LOW #3: anchor on
                                // `return_online_probe` (generic
                                // tick-source) — the underlying
                                // `Err` may come from `node_state`
                                // read OR from audit_log insert
                                // inside the primitive; entity_type
                                // = "node_state" would mis-attribute
                                // the latter.  entity_id stays the
                                // FN since the tick is per-FN.
                                if let Err(audit_err) = audit_log::append(
                                    &pool,
                                    "return_online_probe",
                                    &spec.fiscal_number,
                                    "RETURN_ONLINE_PROBE_LOOP_ERROR",
                                    Severity::Critical,
                                    None,
                                    Some(&payload.to_string()),
                                )
                                .await
                                {
                                    tracing::error!(
                                        audit_error = %audit_err,
                                        fiscal_number = %spec.fiscal_number,
                                        "return_online_probe: CRITICAL audit insert failed; loop continues"
                                    );
                                }
                            }
                        }
                    }
                }
            }
        }
    })
}

#[cfg(test)]
mod ra_tests {
    use super::*;
    use crate::transports::dps::error::DpsError;

    #[test]
    fn dps_error_class_labels_remote_status_and_indeterminate_ra() {
        // RA all-consumers pin: the taxonomy string is DISTINCT for the CS-3 variants
        // (NOT collapsed to "Transport") — this is exactly why slice A/A′ was never
        // behaviour-neutral. Pinned so the taxonomy cannot silently regress.
        assert_eq!(
            dps_error_class(&DpsError::RemoteStatus {
                code: "Unauthenticated".into(),
                message: "x".into(),
                digest: prro_domain::delivery::GrpcStatusDigest::from_transport_digest([0xAB; 32]),
            }),
            "RemoteStatus"
        );
        assert_eq!(
            dps_error_class(&DpsError::Indeterminate {
                code: -4,
                message: "y".into(),
                digest: prro_domain::delivery::DecodedResponseDigest::from_transport_digest(
                    [0xAB; 32]
                ),
            }),
            "Indeterminate"
        );
    }
}
