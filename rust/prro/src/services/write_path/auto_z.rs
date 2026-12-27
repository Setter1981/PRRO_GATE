//! T3 (RULING 3.4) — the UNCONDITIONAL shift-limit auto-Z.
//!
//! When the open shift for an FN reaches its 24h document-derived budget
//! (`now(clock) − SHIFT_OPEN.business_ts ≥ 24h`), the gateway makes a DURABLE Z
//! attempt REGARDLESS of any enforcement toggle: "a shift never crosses the
//! limit without a durable Z attempt/outcome (success, or an escalated failure —
//! RMR — but never silent continuation)".
//!
//! Mechanism (deliberately reuses the whole live Z path, not a parallel one): a
//! synthetic `Z_REPORT` inbox row is minted with a DETERMINISTIC idempotency key
//! (`autoz-<fn>-<shift_hex>`, one per shift → crash-safe / re-tick idempotent;
//! `#2`, `#3`, … appended only after an attempt that can no longer produce a Z,
//! see `internal_attempts`)
//! and driven through [`inline::run`], which routes Z-class ops to
//! `run_z_dispatch`:
//!   - ONLINE shift  → normal online Z dispatch (edges 8/10; failure → edges
//!     4/12 → `RequiresManualReconciliation`).
//!   - OFFLINE shift → Pattern-C local Z (`OFFLINE_LOCAL_ACK`; the T2 close-
//!     reserve guarantees a pool code is available).
//!
//! A Z FAILURE therefore takes the EXISTING Z failure routes (retry / RMR),
//! never a silent continuation — the ruling's core guarantee, for free.
//!
//! **Scheduled Z (operator ruling 2026-12-09).** A register may also have a time of day
//! (`scheduled_z`, migration 044, Kyiv time, can be turned off): when it is on and that time
//! has come since the shift was opened, the SAME tick closes the shift with the SAME synthetic
//! Z — same deterministic key per shift (one Z per shift whatever closes it), same quiescence
//! gate, same write path. Only the inbox row's `correlation_id` (`scheduled_z`), an
//! `AUTO_Z_SCHEDULED_DUE` audit row and the outcome variant (`Scheduled*`) say why. The 24h
//! limit is checked first and stays unconditional.
//!
//! The 24h budget is UNCONDITIONAL: it does NOT consult the per-budget
//! enforcement toggles (those gate only the admission REFUSAL of new ordinary
//! ops). The auto-Z's own inbox row is a `Z_REPORT` (a close-path doc), so the
//! admission time-budget gate bypasses it by doc-type — the Z is never blocked
//! by its own over-budget shift.

use sqlx::SqlitePool;
use tokio::sync::OwnedMutexGuard;

use crate::db::models::enums::{DocState, NodeMode, Protocol, Severity, ShiftState};
use crate::db::repositories::audit_log;
use crate::db::repositories::ingress_inbox::NewInboxEntry;
use crate::db::repositories::node_state;
use crate::db::types::DbShiftId;
use crate::runtime::ingress::seam::FiscalError;
use crate::runtime::ingress::z_builder::{z_gate, ZGate};
use crate::services::registration_check;
use crate::services::stopped_register;
use crate::services::time_budget::{self, Clock, EnforcementToggles, TimeBudgetGate};
use crate::services::write_path::inline;
use crate::services::write_path::inline_map::codes;
use crate::services::write_path::internal_attempts::{self, Claim};
use crate::services::write_path::stage_sign::SigningContext;
use crate::services::write_path::types::hex_encode_lower;
use crate::transports::dps::channel::DpsChannel;
use crate::transports::dps::dto::CheckSignBlob;

/// Outcome of an auto-Z tick for one FN.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AutoZOutcome {
    /// The shift is under the 24h budget, OR there is no open closable shift →
    /// nothing to do.
    NotDue,
    /// A durable Z was issued (reached `OFFLINE_LOCAL_ACK` offline or `ACK`
    /// online), OR an already-issued Z for this shift was resolved on a re-tick.
    Issued,
    /// The Z attempt did NOT succeed but was handled durably (escalated to
    /// `RequiresManualReconciliation` via the existing Z failure route, or a
    /// retryable transient recorded) — NEVER a silent continuation. Carries the
    /// HTTP-facing code from the underlying `FiscalError` for observability.
    Escalated { code: String },
    /// [`Issued`](Self::Issued), triggered by the register's SCHEDULED Z (`scheduled_z`, its
    /// time of day came since the shift opened) before the 24h limit.
    ScheduledIssued,
    /// [`Escalated`](Self::Escalated), triggered by the register's scheduled Z.
    ScheduledEscalated { code: String },
}

/// Why the auto-Z closes a shift.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Trigger {
    /// The unconditional 24h limit (RULING 3.4).
    ShiftLimit,
    /// The register's scheduled Z (operator ruling 2026-12-09), at this minute of the day.
    Schedule { at_minute: i64 },
}

/// The register's scheduled Z, when it is ON and its time of day has come since the shift
/// was opened (`now − shift_seconds`, the same SHIFT_OPEN anchor the 24h budget uses).
async fn scheduled_trigger(
    pool: &SqlitePool,
    fiscal_number: &str,
    shift_seconds: Option<i64>,
    now: chrono::DateTime<chrono::Utc>,
) -> Result<Option<Trigger>, sqlx::Error> {
    use crate::db::repositories::scheduled_z;
    let Some(schedule) = scheduled_z::get(pool, fiscal_number).await? else {
        return Ok(None);
    };
    let Some(secs) = shift_seconds else {
        return Ok(None);
    };
    if !schedule.enabled {
        return Ok(None);
    }
    let opened_at = now - chrono::Duration::seconds(secs);
    Ok(
        scheduled_z::due(schedule.at_minute, opened_at, now).then_some(Trigger::Schedule {
            at_minute: schedule.at_minute,
        }),
    )
}

/// The deterministic synthetic idempotency key of the FIRST attempt at the
/// auto-Z of a given shift (its request id is `sha256` of it; later attempts
/// append their ordinal, `internal_attempts`). One per shift → a crash mid-Z +
/// re-tick resolves the SAME attempt (idempotency, INV-7) instead of minting a
/// second Z.
fn auto_z_idempotency_key(fiscal_number: &str, shift_id_hex: &str) -> String {
    format!("autoz-{fiscal_number}-{shift_id_hex}")
}

/// Whether a shift state is one the auto-Z can close (an OPENED-family shift that
/// still owes a Z). Terminal / in-progress-close states are skipped (a `Closing`
/// / `ClosingLocalPendingDrain` is already being closed; `Closed` / `Error` /
/// `RequiresManualReconciliation` are terminal; `Created` / `Opening` have not
/// reached a closable steady state).
fn is_auto_z_closable(state: ShiftState) -> bool {
    matches!(
        state,
        ShiftState::Opened | ShiftState::OpenedLocalPendingDrain
    )
}

/// Run the unconditional shift-limit auto-Z for one FN (see module docs).
/// Caller holds the FN write-lease (`_gate`) for the whole scope (INV-2).
/// `unsettled_codes`: the App's marks — an automatic Z issued online settles a lost code-request
/// answer first, as any online document does (`TimeBudgetGate::unsettled_codes`).
#[allow(clippy::too_many_arguments)]
pub async fn run_auto_z_if_over_limit(
    pool: &SqlitePool,
    pool_secure: &SqlitePool,
    dps: &dyn DpsChannel,
    sign_ctx: &SigningContext,
    fn_sign: &CheckSignBlob,
    _gate: &OwnedMutexGuard<()>,
    fiscal_number: &str,
    clock: &dyn Clock,
    unsettled_codes: &crate::runtime::fn_gate::UnsettledCodesMarks,
) -> anyhow::Result<AutoZOutcome> {
    // (1) Is there an open, closable shift?
    let ns = match node_state::get(pool, fiscal_number).await? {
        Some(ns) => ns,
        None => return Ok(AutoZOutcome::NotDue),
    };
    if !is_auto_z_closable(ns.shift_state) {
        return Ok(AutoZOutcome::NotDue);
    }
    let Some(shift_id) = ns.current_shift_id else {
        return Ok(AutoZOutcome::NotDue);
    };

    // (2) Is the 24h shift budget over the boundary? UNCONDITIONAL — no toggle.
    //     Else (2') has the register's scheduled Z time come since the shift opened? Either
    //     way the SAME Z below: one deterministic key per shift, whatever closes it.
    let budgets = time_budget::compute_budgets_for_fn(pool, clock, fiscal_number).await?;
    let trigger = if budgets.shift_over_24h() {
        Trigger::ShiftLimit
    } else {
        match scheduled_trigger(pool, fiscal_number, budgets.shift_seconds, clock.now_utc()).await?
        {
            Some(t) => t,
            None => return Ok(AutoZOutcome::NotDue),
        }
    };
    let shift_hex = hex_encode_lower(shift_id.as_bytes());

    // (2b) Z-QUIESCENCE GATE (poisoning fix).  The auto-Z reuses ONE deterministic
    // inbox key per shift (`autoz-<fn>-<shift_hex>`), driven through `inline::run`.
    // If the shift is NOT quiesced (a non-terminal in-flight receipt — e.g. a held
    // `SENDING` — blocks Z aggregation), `inline::run`'s own C10 gate would
    // TERMINALISE that inbox row to REJECTED (`terminalise_inbox_pre_acquire`);
    // because the key is deterministic, EVERY later tick then `Replay`s that
    // REJECTED row and `acquire` (status='NEW') can never re-drive it → the shift
    // stays open FOREVER even after the operator clears the blocker (stuck-shift).
    // So we run the SAME quiescence pass FIRST (short DB txs, no IO/crypto — it
    // inline-finalizes the leading contiguous KVT2 run then reports): only mint
    // when the gate passes.  On `Pending`, mint NOTHING (no inbox row → no
    // poison), emit a best-effort forensic audit, and report NotDue so the NEXT
    // tick retries cleanly once the blocker is resolved.  The gate's exemption (a
    // shift over 24 h of a register that trades) holds here as there: the same function, the
    // same clock, the same lease — `inline::run` asks it again and records what the Z
    // was let through over.
    match z_gate(pool, clock, fiscal_number, shift_id).await {
        Ok(ZGate::Passed { .. }) => {}
        Ok(ZGate::Pending { blocking }) => {
            let blockers: Vec<serde_json::Value> = blocking
                .iter()
                .map(|(id, st)| {
                    serde_json::json!({
                        "document_id": hex_encode_lower(id.as_bytes()),
                        "state": st.as_str(),
                    })
                })
                .collect();
            let payload = serde_json::json!({ "blocking": blockers }).to_string();
            // Best-effort: never let an audit write failure abort the tick.
            let _ = audit_log::append(
                pool,
                "shift",
                &shift_hex,
                "AUTO_Z_QUIESCENCE_PENDING",
                Severity::Warning,
                None,
                Some(&payload),
            )
            .await;
            tracing::info!(
                fiscal_number,
                shift = %shift_hex,
                blocking = blocking.len(),
                "auto_z: shift not quiesced for Z (non-terminal receipt in flight); \
                 minting NO Z this tick — retry once the blocker resolves"
            );
            return Ok(AutoZOutcome::NotDue);
        }
        Err(e) => {
            // A quiescence-pass error (short tx) is transient/structural; never
            // panic the tick and never mint a poisonable row — report NotDue so a
            // later tick retries.
            tracing::error!(
                fiscal_number,
                shift = %shift_hex,
                error = %format!("{e:?}"),
                "auto_z: z-quiescence pass errored; minting NO Z this tick"
            );
            return Ok(AutoZOutcome::NotDue);
        }
    }

    // The synthetic Z must carry the shift's OWN recovery identity (driver_id +
    // signing cashier) — the Z build path requires both (z_builder). Recover them
    // from the shift's SHIFT_OPEN doc: `signed_by_cashier_id` is on
    // `fiscal_documents`; `driver_id` lives on the originating `ingress_inbox`
    // row (joined by request_id). So the auto-Z signs as the shift owner.
    let ident: Option<(Option<String>, Option<String>)> = sqlx::query_as(
        // ordering-justified: `ux_fd_fn_lnd(fiscal_number, lnd)` is UNIQUE and this query is
        // scoped to a single shift of one `fiscal_number`, so `lnd` is unique here.
        "SELECT ii.driver_id, fd.signed_by_cashier_id \
         FROM fiscal_documents fd \
         JOIN ingress_inbox ii ON ii.request_id = fd.request_id \
         WHERE fd.fiscal_number = ? AND fd.shift_id = ? AND fd.doc_type = 'SHIFT_OPEN' \
         ORDER BY fd.lnd ASC LIMIT 1",
    )
    .bind(fiscal_number)
    .bind(DbShiftId(shift_id))
    .fetch_optional(pool)
    .await?;
    let (open_driver_id, open_cashier_id) = match ident {
        Some((d, c)) => (d, c),
        None => {
            // No SHIFT_OPEN doc for an open, over-budget shift is a structural
            // breach — but never panic on the tick path; escalate observably.
            tracing::error!(
                fiscal_number,
                "auto_z: over-limit shift has no SHIFT_OPEN doc to recover identity"
            );
            return Ok(AutoZOutcome::Escalated {
                code: "AUTO_Z_NO_SHIFT_OPEN_DOC".to_string(),
            });
        }
    };

    // (3) Mint (idempotently) the synthetic Z_REPORT inbox row for THIS shift and
    // drive it through the real write path. A deterministic key means a re-tick
    // after a crash mid-Z resolves the SAME attempt (INV-7), never a second Z; a new attempt
    // is made only when the last one can no longer produce a Z (`internal_attempts`).
    // (`shift_hex` computed above at the quiescence gate.)
    let first_key = auto_z_idempotency_key(fiscal_number, &shift_hex);
    // A Z carries no total; business_ts = the injected now (the close instant).
    let business_ts = clock.now_utc().to_rfc3339();
    let payload_json = "{}".to_string();
    let payload_sha256_canonical: [u8; 32] =
        <sha2::Sha256 as sha2::Digest>::digest(payload_json.as_bytes()).into();
    let entry = NewInboxEntry {
        // The key and the id are the attempt's (`internal_attempts::claim`).
        request_id: [0; 16],
        fiscal_number: fiscal_number.to_string(),
        protocol: Protocol::Rest,
        operation_type: "Z_REPORT".to_string(),
        idempotency_key: first_key.clone(),
        payload_json,
        payload_sha256_canonical,
        correlation_id: Some(
            match trigger {
                Trigger::ShiftLimit => "auto_z",
                Trigger::Schedule { .. } => "scheduled_z",
            }
            .to_string(),
        ),
        // The Z is signed as the shift's OWNER (recovered from the SHIFT_OPEN
        // doc) — the Z build path requires both driver_id + signing cashier.
        signed_by_cashier_id: open_cashier_id,
        driver_id: open_driver_id,
        business_ts: Some(business_ts),
        total_sum_kop: None,
    };

    let escalated = |code: &str| {
        let code = code.to_string();
        match trigger {
            Trigger::ShiftLimit => AutoZOutcome::Escalated { code },
            Trigger::Schedule { .. } => AutoZOutcome::ScheduledEscalated { code },
        }
    };
    let purpose = internal_attempts::Purpose {
        first_key,
        entity_type: "shift",
        entity_id: shift_hex.clone(),
        exhausted_event: ATTEMPTS_EXHAUSTED_EVENT,
    };
    let refused = match refused_by_the_mode(ns.mode) {
        Some(code) => Some(stopped_register::refusal_code(pool, fiscal_number, code).await),
        // The tax service said the register is not registered: the guard refuses the Z in every mode.
        None => registration_check::suspicion_stands(pool, fiscal_number)
            .await?
            .then_some(codes::NODE_BLOCKED),
    };
    let (row, new) = match internal_attempts::claim(pool, purpose, entry, refused).await? {
        Claim::New(row) => {
            // The schedule, not the 24h limit, is what closes this shift: said once per shift.
            // Best-effort.
            if let (Trigger::Schedule { at_minute }, false) = (
                trigger,
                already_said(pool, &shift_hex, "AUTO_Z_SCHEDULED_DUE")
                    .await
                    .unwrap_or(false),
            ) {
                let payload = serde_json::json!({
                    "fiscal_number": fiscal_number,
                    "at": crate::db::repositories::scheduled_z::minute_text(at_minute),
                    "now": clock.now_utc().to_rfc3339(),
                })
                .to_string();
                let _ = audit_log::append(
                    pool,
                    "shift",
                    &shift_hex,
                    "AUTO_Z_SCHEDULED_DUE",
                    Severity::Info,
                    None,
                    Some(&payload),
                )
                .await;
            }
            (row, true)
        }
        Claim::Stands(row) => (row, false),
        // The register's mode would refuse the Z: no attempt is spent on it, the next tick asks
        // again.
        Claim::Refused(code) => return Ok(escalated(code)),
        Claim::Exhausted => return Ok(escalated(ATTEMPTS_EXHAUSTED_EVENT)),
        Claim::Conflict => {
            // A DIFFERENT payload already used this deterministic key — impossible
            // for our fixed synthetic payload, but never panic on a runtime path.
            tracing::error!(
                fiscal_number,
                shift = %shift_hex,
                "auto_z: idempotency-key conflict on the synthetic Z row (unexpected)"
            );
            return Ok(AutoZOutcome::Escalated {
                code: "AUTO_Z_INBOX_CONFLICT".to_string(),
            });
        }
    };

    // The auto-Z's own row is a close-path Z → the time-budget admission gate
    // bypasses it by doc-type. Pass an enforcement-OFF gate carrying the injected
    // clock (behaviour-neutral for a Z; keeps the ONE clock threaded).
    let budget_gate = TimeBudgetGate::new(
        clock,
        EnforcementToggles {
            shift_24h: false,
            session_36h: false,
            month_168h: false,
        },
    )
    .with_unsettled_codes(unsettled_codes);

    match inline::run(
        pool,
        pool_secure,
        dps,
        sign_ctx,
        fn_sign,
        _gate,
        &row,
        budget_gate,
    )
    .await
    {
        // The standing request's Z waits for a person's ruling: it is not issued by this tick, and
        // no other attempt is made over it.
        Ok(outcome) if outcome.document_state == DocState::RequiresManualReconciliation => {
            Ok(escalated(codes::AWAITS_OPERATOR_RULING))
        }
        Ok(outcome) => {
            tracing::info!(
                fiscal_number,
                shift = %shift_hex,
                doc_state = ?outcome.document_state,
                trigger = ?trigger,
                "auto_z: durable Z issued (24h shift boundary or the register's schedule)"
            );
            Ok(match trigger {
                Trigger::ShiftLimit => AutoZOutcome::Issued,
                Trigger::Schedule { .. } => AutoZOutcome::ScheduledIssued,
            })
        }
        Err(e) => {
            // NEVER silent: run_z_dispatch already routed a hard reject to
            // RequiresManualReconciliation (edges 4/12) or recorded a retryable
            // transient; surface the code for the tick's audit. A subsequent tick
            // re-drives (retryable) or sees the terminal (RMR) and does not loop.
            let code = fiscal_error_code(&e);
            // A refusal before the document (the session's BEGIN pending: no codes yet) leaves
            // the row `NEW`: freed as a program's is, so that waiting costs no attempt.
            if new {
                inline::release_refused_request(pool, &row, &e).await;
            }
            tracing::info!(
                fiscal_number,
                shift = %shift_hex,
                code = %code,
                error = %format!("{e:?}"),
                "auto_z: Z attempt did not succeed — handled via the existing Z \
                 failure route (retry / RMR), never silent"
            );
            Ok(escalated(&code))
        }
    }
}

/// The automatic Z's attempts for a shift are used up (`internal_attempts::MAX_ATTEMPTS`): one
/// CRITICAL audit row per shift, and the code of every later tick. A person closes the shift.
pub(crate) const ATTEMPTS_EXHAUSTED_EVENT: &str = "AUTO_Z_ATTEMPTS_EXHAUSTED";

/// The code of the refusal a new document meets in this mode (`stage_acquire`'s mode guard, which
/// stays the one that decides), `None` where it is admitted. A stop that only waits for the tax
/// service is named afterwards (`stopped_register::refusal_code`).
fn refused_by_the_mode(mode: NodeMode) -> Option<&'static str> {
    match mode {
        NodeMode::Online | NodeMode::GoingOffline | NodeMode::Offline => None,
        NodeMode::GoingOnline => Some(codes::NODE_GOING_ONLINE),
        NodeMode::StopMode => Some(codes::NODE_STOP_MODE),
        NodeMode::Blocked => Some(codes::NODE_BLOCKED),
        NodeMode::CryptoDegraded => Some(codes::NODE_CRYPTO_DEGRADED),
        NodeMode::Deregistered => Some(codes::REGISTER_DEREGISTERED),
    }
}

/// Is `event` recorded for the shift already?
async fn already_said(pool: &SqlitePool, shift_hex: &str, event: &str) -> sqlx::Result<bool> {
    let said: Option<i64> = sqlx::query_scalar(
        "SELECT 1 FROM audit_log \
         WHERE entity_type = 'shift' AND entity_id = ? AND event_type = ? LIMIT 1",
    )
    .bind(shift_hex)
    .bind(event)
    .fetch_optional(pool)
    .await?;
    Ok(said.is_some())
}

/// The stable HTTP-facing code carried by a `FiscalError` (mirror of
/// `inline_map::code_of`, re-derived here to avoid widening that crate-private
/// helper's visibility for this observability-only use).
fn fiscal_error_code(e: &FiscalError) -> String {
    match e {
        FiscalError::ShiftGuardRefused { code, .. }
        | FiscalError::OfflineRefused { code, .. }
        | FiscalError::Internal { code, .. } => code.to_string(),
        FiscalError::ShiftNotOpen { .. } => "NO_OPEN_SHIFT".to_string(),
        FiscalError::DpsRejected { .. } => "FISCAL_REJECTED".to_string(),
        FiscalError::CashierShiftOpenElsewhere { .. } => "CASHIER_SHIFT_OPEN_ELSEWHERE".to_string(),
        FiscalError::OfflineCodesTooFewForShift { .. } => {
            "OFFLINE_CODES_TOO_FEW_FOR_SHIFT".to_string()
        }
        FiscalError::OfflineCodesTooFewToClose { .. } => {
            "OFFLINE_CODES_TOO_FEW_TO_CLOSE".to_string()
        }
        FiscalError::SignFailure { .. } => "SIGN_FAILED".to_string(),
        FiscalError::ZSurfaceNotReady { .. } => "Z_SURFACE_NOT_READY".to_string(),
        FiscalError::NotImplemented { .. } => "NOT_IMPLEMENTED".to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// FW-1 mutation teeth — `fiscal_error_code -> "xyzzy".into()` (it feeds
    /// `AutoZOutcome::Escalated { code }` / `ScheduledEscalated` and the warn log): every
    /// `FiscalError` variant maps to its exact stable code, the same one `inline_map::code_of`
    /// (which this mirrors) gives.
    #[test]
    fn fiscal_error_code_maps_every_variant_like_code_of() {
        let request_id = [0x5A; 16];
        let cases = [
            (
                FiscalError::NotImplemented { request_id },
                "NOT_IMPLEMENTED",
            ),
            (FiscalError::ShiftNotOpen { request_id }, "NO_OPEN_SHIFT"),
            (FiscalError::SignFailure { request_id }, "SIGN_FAILED"),
            (
                FiscalError::DpsRejected {
                    request_id,
                    server_refusal: None,
                },
                "FISCAL_REJECTED",
            ),
            (
                FiscalError::CashierShiftOpenElsewhere {
                    request_id,
                    other_fiscal_number: "4000000099".into(),
                },
                "CASHIER_SHIFT_OPEN_ELSEWHERE",
            ),
            (
                FiscalError::OfflineCodesTooFewForShift {
                    request_id,
                    free_codes: 2,
                    codes_needed: 3,
                },
                "OFFLINE_CODES_TOO_FEW_FOR_SHIFT",
            ),
            (
                FiscalError::OfflineCodesTooFewToClose {
                    request_id,
                    free_codes: 1,
                    codes_needed: 2,
                },
                "OFFLINE_CODES_TOO_FEW_TO_CLOSE",
            ),
            (
                FiscalError::ZSurfaceNotReady { request_id },
                "Z_SURFACE_NOT_READY",
            ),
            (
                FiscalError::OfflineRefused {
                    request_id,
                    code: "NODE_STOP_MODE",
                },
                "NODE_STOP_MODE",
            ),
            (
                FiscalError::ShiftGuardRefused {
                    request_id,
                    code: "SHIFT_CLOSING_IN_FLIGHT",
                },
                "SHIFT_CLOSING_IN_FLIGHT",
            ),
            (
                FiscalError::Internal {
                    request_id,
                    code: "ACQUIRE_INTERNAL",
                },
                "ACQUIRE_INTERNAL",
            ),
        ];
        for (e, code) in &cases {
            assert_eq!(fiscal_error_code(e), *code, "{e:?}");
            assert_eq!(
                fiscal_error_code(e),
                crate::services::write_path::inline_map::code_of(e),
                "{e:?}: auto-Z's code and the write path's code must agree"
            );
        }
    }

    /// FW-1 mutation teeth — `auto_z_idempotency_key -> "xyzzy"` (constant).
    /// The key is `autoz-<fn>-<shift_hex>`, UNIQUE PER SHIFT (the module invariant
    /// "one per shift"). A constant collapses the key across shifts, so a SECOND
    /// over-limit shift on the same FN replays the FIRST shift's Z inbox row →
    /// reports Issued but mints NO Z for shift #2, leaving it over the 24h wall
    /// with no durable Z (RULING 3.4 violation, frozen INV #4 idempotency). The
    /// `t3_auto_z_ticker` suite only ever drives ONE shift per FN, so the
    /// cross-shift collision is unpinned. This pins per-shift distinctness (and
    /// the request_id anchor derived from it) directly at the source.
    #[test]
    fn auto_z_key_and_request_id_are_distinct_per_shift() {
        let fnum = "4000000042";
        let k1 = auto_z_idempotency_key(fnum, "aaaaaaaa");
        let k2 = auto_z_idempotency_key(fnum, "bbbbbbbb");
        // Different shifts (same FN) → different keys. A constant fails this.
        assert_ne!(
            k1, k2,
            "auto-Z idempotency key must be per-shift; a constant collapses \
             shift #2 onto shift #1's Z (RULING 3.4: no shift crosses 24h without a Z)"
        );
        // The request_id anchor (sha256 of the key) must therefore also differ.
        assert_ne!(
            internal_attempts::request_id_of(&k1),
            internal_attempts::request_id_of(&k2),
            "auto-Z request_id (sha256 of the key) must be per-shift"
        );
        // Same shift → same key: the crash-resume re-tick idempotency (INV-7)
        // the mutation would keep — pinned so the teeth are specific to the
        // per-shift half, not the determinism half.
        assert_eq!(
            auto_z_idempotency_key(fnum, "aaaaaaaa"),
            k1,
            "same shift must yield the same key (crash-mid-Z re-tick resolves the same row)"
        );
    }
}
