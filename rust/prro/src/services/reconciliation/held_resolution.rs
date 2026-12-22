//! bd `PRRO_GATE-6bj` step 2, slice 1 — resolve a held send `Accepted` automatically when the tax
//! service provably holds OUR document.
//!
//! ## The hold
//!
//! A lost answer after the call started, or a `-3 ERROR_SAVE`, leaves the document resting `SENDING`
//! under an `OUTCOME_OBSERVED + PENDING_APPLY` reservation (`routing_class = TransientRetry`), the
//! node in `STOP_MODE`. Boot leaves a crashed call in the same shape. Until now only an operator could
//! release it (`prro admin resolve-operator-pending`), and [`super::held_evidence_probe`] only recorded
//! what `lastChk` said.
//!
//! ## The evidence, and why it is enough for ONE verdict
//!
//! The tax service offers no lookup by local number (`query_by_local_identity` →
//! `QueryNotSupported`). What it does offer is `lastChk`: the id of its latest check for the register
//! and that check's signed content (`data_sign`, an attached CMS whose `eContent` is the XML it
//! received). While the hold rests, nothing of ours can reach the tax service after the held document:
//! `STOP_MODE` refuses new documents, the delivery fence refuses every other send of the register, and
//! a code request is refused while a reservation is active. So the latest check is exactly one of:
//!
//!   * the held document itself — `sha256(eContent) == unsigned_xml_sha256` of the held document;
//!   * its predecessor — `sha256(eContent) == previous_hash` of the held document;
//!   * something foreign (or unreadable).
//!
//! Only the first is a proof, and only the first resolves: [`decide`] returns
//! [`Decision::Accept`] for it, with the tax service's own id as the server fiscal number. Every other
//! answer — predecessor, foreign, unreadable, no checks, a failed probe — keeps the hold exactly as it
//! is (the [`super::held_evidence_probe`] audit row stays the record). There is NO `NotAccepted` in
//! this slice: "the latest check is our predecessor" might be a lagging tax service.
//!
//! ## The resend arm (slice E1a)
//!
//! When the latest check is the held document's PREDECESSOR (for the register's first document: no
//! check at all, below) — and only then — the tax service shows
//! that it does not hold the document, so the resolver sends the SAME stored bytes again
//! ([`crate::services::write_path::stage_send::resend_held`]): at most
//! [`HELD_RESEND_MAX_WIRE_ATTEMPTS`] wire attempts per document in total, the first send included,
//! one per resolver pass, [`HELD_RESEND_MIN_GAP_SECS`] after the newest attempt; an ONLINE-origin
//! document of the kinds above (the node seed still its `previous_hash`), or a drain hold (slice
//! E2, below). The answer decides:
//!
//!   * an id → `Accepted` through the same completion as a `lastChk` proof;
//!   * `-12` whose `store` is the document's own content hash (the tax service refuses an exact copy
//!     of a document it holds, naming it as its tip) → `lastChk` once more, and [`decide`] again:
//!     only a `lastChk` showing our document, with its id, resolves. Never on `-12` alone;
//!   * for an online shift open / Z, a refusal over the shift's own state (`-2` "the shift is
//!     open", `-15` "no open shift") → the same: `lastChk` once more (below);
//!   * anything else → the hold stays.
//!
//! When the attempts are spent the resolver goes on asking `lastChk` only (our document there →
//! accepted); sending further is the operator's («Передати ще раз», below — no cap). Since bd
//! `PRRO_GATE-e69` step 3 an attempt that provably NEVER LEFT (the evidence below) is not counted
//! against the cap — nothing of it reached the tax service: the cap is three attempts that MAY
//! have reached it (`delivery_reservation::authorize_resend`).
//!
//! The minimum gap guards a previous attempt that may still be in flight at the tax service. One
//! that provably NEVER LEFT (the transport's `NoResponse{LocalHandshakeFailure}` evidence: the
//! first send's on its reservation, `delivery_reservation::is_never_left_evidence`; a resend's on
//! its own `transport_trace` row, `transport_trace::RESEND_NEVER_LEFT_ERROR_KIND`) was never in
//! flight: after such a newest attempt the gap does not apply, online and drain holds alike. Every
//! earlier attempt was permitted only after the gap from the one before it (or after one that never
//! left), so none of them can be in flight either.
//!
//! ### The register's first document
//!
//! A held document may have NO predecessor: its `previous_hash` is `NULL` (its signed XML carries an
//! empty `<MAC></MAC>`) and the ledger holds no document issued before it ([`HeldPredecessor`]).
//! What the tax service shows before it is "no document of this register" — `NotFound`, or the real
//! service's OK with neither id nor content ([`ProbeOutcome::holds_no_document`]) — and for exactly
//! that document the answer leads where "the predecessor" leads: the resend arm, with every rule
//! above. For a document that has history before it, "no document" is a contradiction a person must
//! see: the hold stays ([`KeepReason::NoChecks`]). In life the first document of a new register is
//! an online shift open.
//!
//! ### An online shift open and an online Z
//!
//! They are this resolver's under the rules above and no others ([`AUTO_RESOLVABLE_DOC_TYPES`]).
//! While one is held its shift stays `OPENING` / `CLOSING` (nothing sends it to manual
//! reconciliation); the acceptance — the same completion a person's `Accepted` runs — moves it in
//! the same transaction (`OPENING → OPENED`; `CLOSING → CLOSED` with the counted drawer), and the
//! convergence takes the document to `ACK` before the register trades. One that never left stays a
//! hold too (it is not aborted and re-issued offline as a sale is) and goes with the resend. Two
//! refusals of a RESEND speak of the shift's state: `-2` and `-15` — on a race with a lagging
//! `lastChk` they may mean that the tax service took the first send and the shift already stands
//! where the document moves it. Such a refusal is not an acceptance and not a "not accepted":
//! `lastChk` is asked once more; our document there, with its id → accepted; otherwise the refusal
//! is recorded as any other and the hold stays. (`-2` / `-15` on a FIRST send never come here: a
//! refused shift open is `REJECTED`, a Z's hold is `ProbeRequired` — a person's.)
//!
//! Live facts behind it (test server, 2026-12-12): an exact copy of an accepted document is refused
//! `-12` with its own hash and no second fiscal number is issued; `lastChk` does not lag.
//!
//! ## A transient hold of the drain (slice E2, bd `PRRO_GATE-e69` step 2)
//!
//! The drain sends the offline backlog; a link lost in the middle of it (a send that never left, or
//! a lost answer) holds an OFFLINE document the same way (`record_outcome` stops the register), and
//! escalates no shift. Such a DRAIN HOLD — a transient hold whose document is offline-origin and a
//! document of the register's live session (`DRAINING`; `OPEN` after an interrupted drain — the
//! section below), the stop over it having sent no shift to
//! manual reconciliation ([`is_drain_hold`], one definition read here and by the permit) — is this
//! resolver's too, of ANY document type the drain sends (the session's BEGIN, a sale, a return,
//! service cash, a cash advance, a shift open or a Z issued offline; the session's END, an online
//! issuance, has a section of its own below):
//!
//!   * `lastChk` shows the held document → accepted with the tax service's id, the same completion
//!     ([`accept_with_tax_service_id`], this resolver's actor), then what the operator's «Передати
//!     ще раз» does after its acceptance and nothing more: part 1's resume
//!     (`delivery_resume::resume_after_ruling`) — for a drain hold always its quiet no-op (D1: no
//!     shift in manual reconciliation, by the definition). [`converge_after_accept`] runs no
//!     convergence arm for an offline document: it rests `SENT`, the node `GOING_ONLINE`, and the
//!     drain's next tick replays it (`lastChk` → `KVT1` → `KVT2` → `ACK`) and delivers the rest of
//!     the backlog and the END;
//!   * `lastChk` shows its predecessor → the resend arm above with the drain's rules: NO seed check
//!     (the predecessor is proven on the wire by that `lastChk`, as for the operator's resend), the
//!     cap, the gap (waived after an attempt that never left), not a hold boot restored, the bytes
//!     check;
//!   * anything else, or no answer → the hold stays.
//!
//! A hold of a DEFINITE refusal is never this resolver's: its SELECT is the transient relation. Nor
//! is a transient one whose drain stop escalated a shift (the drain judged it one for a person — our
//! own defect behind an answer it could not use, the `WrapperBug` routing over a lost-answer leaf):
//! it is resolved exactly as before slice E2 (an offline document of the types above accepted from
//! `lastChk`, never sent again), and nothing is sent on a register with a shift in manual
//! reconciliation.
//!
//! ### The session's END
//!
//! The drain closes the session with its END, an ONLINE issuance after the whole backlog. An END
//! whose send ended as a hold (a lost answer, a `-3`, a send that never left) rests like any
//! document of the delivery: the register stopped, no shift escalated, nobody called. It is this
//! resolver's by its own definition ([`is_held_session_end`]) under the rules of every online hold:
//! `lastChk` shows the END → accepted with the tax service's id; `lastChk` shows the document
//! before it (the last of the backlog) → the same bytes are sent again — the seed check, the cap,
//! the gap and the never-left rule as above; anything else → the hold stays, a verdict for a person
//! (never an answer that cannot be read) marked as over a drain hold
//! ([`HELD_NEEDS_A_PERSON_EVENT`]). After the acceptance — this resolver's, «Передати ще раз»'s or
//! a person's `Accepted` — the END rests `SENT` and the register
//! goes `STOP_MODE → GOING_ONLINE`; the drain's next tick finalizes over the issued END (its
//! crash-recovery path: session `CLOSED`, the shifts moved, node `ONLINE`), and the online
//! convergence takes the END to `ACK`. A person's `NotAccepted` of such an END is refused
//! (`operator_completion`): a session has one END, and only its delivery closes it. An END whose
//! stop DID escalate a shift (a definite refusal; the `WrapperBug` routing) stays the operator's.
//!
//! ## While the tax service cannot be asked (bd `PRRO_GATE-e69` step 3)
//!
//! The register sells offline while the tax service cannot be asked; once it answers something
//! that can be read, today's rules apply unchanged. An answer that says nothing about what the tax
//! service holds ([`says_nothing`]: an error status of the call, `-3` / `-4`, a body that does not
//! decode, a check that cannot be opened) is no answer: it neither stops the register nor marks
//! the hold for a person. A pass whose `lastChk` could not be asked, or answered so,
//! does nothing by itself and spends no attempt: it REPORTS it
//! ([`HeldResolution::last_chk_not_asked`]), and the supervisor's held-probe tick interrupts the
//! drain stopped over its hold (`offline_sync::drain_interrupt::interrupt`: `STOP_MODE →
//! OFFLINE`, the session `DRAINING → OPEN`; already interrupted → nothing). `prro admin
//! check-held` does not interrupt. A pass whose `lastChk` WAS answered, over a drain interrupted
//! with this hold, first restores the classic stop (`drain_interrupt::restore_stop`, its own short
//! transaction) and then runs everything below exactly as it is: accepted → the completion takes
//! the register `STOP_MODE → GOING_ONLINE` and the drain's own `OPEN → DRAINING` follows; a
//! resend with no answer leaves the classic stop (the next pass that cannot ask interrupts
//! again); anything the tax service answers that does not heal (an unknown tip, a definite
//! refusal of the resend, the attempts spent) leaves the register stopped, as before. A drain hold
//! is a document of the register's live session `DRAINING` or `OPEN`
//! ([`DRAIN_HOLD_SESSION_STATES`]): an offline document rests `SENDING` under an `OPEN` session
//! only after an interrupt. A held END is not interrupted (`drain_interrupt`, I2): while the tax
//! service cannot be asked the register stays stopped, and heals when it answers.
//!
//! ## The operator's authority beside it (bd `PRRO_GATE-frt` part 3)
//!
//! The same door (`stage_send::resend_held`) has a second caller: the operator's «Передати ще раз»
//! ([`super::delivery_retry`]) for an OFFLINE document the drain holds — a definite refusal's hold,
//! which this resolver never touches, and a transient one whose attempts the resolver has spent —
//! and for an ONLINE document the resend arm above may take (the session's held END among them),
//! its attempts spent.
//! Each resend carries its authority (`delivery_reservation::ResendAuthority`): this resolver's is
//! exactly its rules above (`ResendAuthority::held_resolver`: the cap of
//! [`HELD_RESEND_MAX_WIRE_ATTEMPTS`]; transient holds — online ones of its document types with the
//! seed check, drain holds of any type without it); the operator's — a person's decision, recorded
//! at every press — is an offline-origin drain hold of a retried class, no seed check (the
//! predecessor is proven by `lastChk`, asked with this module's [`decide`]), or an online transient
//! hold of this resolver's document types or the session's held END, its seed check kept; no cap,
//! the same minimum gap (no never-left waiver) and the same bytes check. Its acceptance is this module's completion with the
//! tax service's id ([`accept_with_tax_service_id`]), the operator as the actor, and for an online
//! document [`converge_after_accept`] after it.
//!
//! ## What an `Accept` does
//!
//! It runs the SAME orchestrator the CLI uses —
//! [`super::operator_completion::complete_operator_resolution_as`] with
//! `Accepted { fiscal_number: <the tax service's id> }` — in one `BEGIN IMMEDIATE` together with a
//! `HELD_AUTO_RESOLVED` audit row, attributed to [`HELD_RESOLVER_ACTOR`]. Then, still under the
//! register's write lease, it drives that one document on to `ACK` with the online-convergence arms
//! ([`converge_after_accept`]); otherwise the next sale could land first, the `SENT` probe would see
//! that newer check, take the "superseded" branch, and the accepted document would rest `SENT`
//! forever (blocking the shift's Z quiescence). The CLI's `resolve-operator-pending` runs the same
//! [`converge_after_accept`] after an operator `Accepted`. For a drain hold, part 1's resume comes
//! first and the convergence leaves the document to the drain (slice E2, above). For the session's
//! END the register is `GOING_ONLINE`, so the convergence waits for the drain's finalize.
//!
//! ## Fences
//!
//! * **The only send is the resend arm's**, and it sends nothing new: the document's stored signed
//!   bytes, checked against the envelope hash of the first send when the permit is minted and again
//!   at the wire door, at most [`HELD_RESEND_MAX_WIRE_ATTEMPTS`] wire attempts in total. The
//!   convergence arms read `lastChk` and [`super::online_convergence::converge_document`] never
//!   re-drives an `ERROR_RETRYABLE` sibling. Boot never sends.
//! * Wire calls run under the register's lease but outside every write transaction (invariant #1).
//! * Scope: `TransientRetry` holds only (the probe's own SELECT), and of those only sales, returns,
//!   service in/out, cash advance, shift opens and Z reports — and, slice E2, a drain hold of any
//!   type, and the held END of the session being delivered. An online `SHIFT_CLOSE`, a session's END
//!   whose stop escalated a shift, an offline document
//!   outside the session being delivered or under a drain stop that escalated a shift, a register
//!   whose `node_state` was rebuilt at boot (NC-03, operator-only) and a document without a content
//!   hash are left to the operator.
//! * A race with the operator is settled by the completion's own authority CAS (generation + active
//!   pointer + `PENDING_APPLY`): the second resolution fails and its transaction rolls back.

use std::time::Duration;

use sha2::{Digest, Sha256};
use sqlx::{SqliteConnection, SqlitePool};

use super::delivery_resume::{manual_reconciliation, resume_after_ruling};
use super::held_evidence_probe::{self, HeldEvidence};
use super::last_chk_probe::{self, ProbeOutcome};
use super::online_convergence;
use super::operator_completion::{complete_operator_resolution_as, OperatorCompletionError};
use super::runtime::RuntimeView;
use crate::db::models::enums::Severity;
use crate::db::models::ids::DocumentId;
use crate::db::repositories::audit_log;
use crate::db::repositories::delivery_reservation::{
    CompletionResult, OperatorResolution, ResendAuthority, ReservationId,
    HELD_TRANSIENT_HOLD_FROM_WHERE,
};
use crate::db::repositories::fiscal_documents;
use crate::db::tx::with_immediate;
use crate::db::types::DbOfflineSessionId;
use crate::services::offline_sync::backlog_drain::session_end_request_id;
use crate::services::write_path::error_routing::RetryClass;
use crate::services::write_path::stage_send::{self, ResendVerdict};
use crate::transports::dps::dto::CheckAck;

/// How often the supervisor asks about a resting hold. Hardcoded (the D6 no-knob precedent). With
/// nothing held a tick is one SELECT per register and no wire call; with a hold resting it is one
/// `lastChk` a minute. After a failed probe the supervisor backs off to
/// [`held_evidence_probe::HELD_PROBE_TICK_INTERVAL`]. A register STOPPED over its hold is asked
/// every [`HELD_RESOLVE_STOPPED_TICK_INTERVAL`] instead for its first
/// [`HELD_RESOLVE_STOPPED_FAST_WINDOW`], then at this interval again (a failed probe then waits
/// this interval too, not the five minutes).
pub const HELD_RESOLVE_TICK_INTERVAL: Duration = Duration::from_secs(60);

/// How often the supervisor asks about the hold of a register in `STOP_MODE` (it cannot sell until
/// the hold is resolved) during its first [`HELD_RESOLVE_STOPPED_FAST_WINDOW`] stopped: every ten
/// seconds, failed probe or not — one `lastChk` per such register. Operator 2026-12-14 ("30–60 s —
/// can be more often"), after the rehearsal where the link came back and the register stayed
/// stopped for six minutes. The resend rules are NOT faster: a resend still waits
/// [`HELD_RESEND_MIN_GAP_SECS`] and the document's [`HELD_RESEND_MAX_WIRE_ATTEMPTS`]; only the
/// asking is.
pub const HELD_RESOLVE_STOPPED_TICK_INTERVAL: Duration = Duration::from_secs(10);

/// How long a register is asked every [`HELD_RESOLVE_STOPPED_TICK_INTERVAL`] after the supervisor
/// first sees it in `STOP_MODE`: ten minutes. After that it is asked every
/// [`HELD_RESOLVE_TICK_INTERVAL`] (a failed probe waits as long) — a hold nobody can settle does
/// not cost the tax service a signed `lastChk` every ten seconds for a night. The window starts
/// again when the register has left `STOP_MODE` and is stopped again.
pub const HELD_RESOLVE_STOPPED_FAST_WINDOW: Duration = Duration::from_secs(10 * 60);

/// The audit `event_type` of an automatic resolution.
pub const HELD_AUTO_RESOLVED_EVENT: &str = "HELD_AUTO_RESOLVED";

/// The `actor` of an automatic resolution — on the `HELD_AUTO_RESOLVED` row and on the
/// orchestrator's `OPERATOR_COMPLETION` row, so a reader can tell the gateway decided, not a person.
pub const HELD_RESOLVER_ACTOR: &str = "system:held-resolver";

/// The severity of a resolution's audit rows (`OPERATOR_COMPLETION` and the acceptance's own row)
/// by who decided: this resolver's is routine recovery — nobody has to act — a WARNING; a
/// person's stays CRITICAL.
pub(crate) fn resolution_severity(actor: Option<&str>) -> Severity {
    if actor == Some(HELD_RESOLVER_ACTOR) {
        Severity::Warning
    } else {
        Severity::Critical
    }
}

/// Slice E1a — wire attempts per held document, IN TOTAL: the first send plus two resends. After
/// that the resolver goes on with `lastChk` only.
pub const HELD_RESEND_MAX_WIRE_ATTEMPTS: i64 = 3;

/// Slice E1a — the least time between a document's newest wire attempt (its wire start) and the
/// next one, or an operator's "not accepted" after a resend: the longest per-call `send_chk`
/// deadline production can run with (`config::DPS_REQUEST_TIMEOUT_MAX_SECONDS`, the clamp ceiling
/// of `[supervisor.dps] request_timeout_seconds`) plus one minute. Before that the previous attempt
/// may still be in flight at the tax service, and two concurrent copies were never observed live.
pub const HELD_RESEND_MIN_GAP_SECS: i64 =
    crate::config::DPS_REQUEST_TIMEOUT_MAX_SECONDS as i64 + 60;

/// Audit `event_type`, written BEFORE a resend's wire call (with its trace row).
pub const HELD_RESEND_INTENT_EVENT: &str = "HELD_RESEND_INTENT";

/// Audit `event_type`, written after a resend's wire call: what the tax service answered.
pub const HELD_RESEND_RESULT_EVENT: &str = "HELD_RESEND_RESULT";

/// Audit `event_type` (CRITICAL, once per hold): the stored bytes no longer hash to the first send's
/// envelope hash — nothing was sent.
pub const HELD_RESEND_BYTES_DIFFER_EVENT: &str = "HELD_RESEND_BYTES_DIFFER";

/// The document types this resolver resolves online. Explicit, so a new type is out until someone
/// puts it in (`SHIFT_CLOSE` is out; the session's END is not here — it is taken by its own
/// definition, [`is_held_session_end`], never by its type). One definition: the resend permit
/// (`delivery_reservation::authorize_resend`) refuses the rest, and so does the operator's
/// «Передати ще раз» of an online document (`delivery_retry::check`).
pub(crate) const AUTO_RESOLVABLE_DOC_TYPES: &[&str] = &[
    "SELL",
    "RETURN",
    "SERVICE_IN",
    "SERVICE_OUT",
    "CASH_ADVANCE_EPZ",
    "SHIFT_OPEN",
    "Z_REPORT",
];

/// The refusals that speak of the shift's own state: `-2` (the shift is already open) and `-15`
/// (no open shift). Over a RESEND of a document that moves the shift they may mean that the tax
/// service took the first send and only its `lastChk` lagged: [`resend_arm`] asks once more.
const SHIFT_STATE_REFUSALS: [i32; 2] = [-2, -15];

/// The NC-03 marker: boot rebuilt the register's `node_state` around this reservation. Operator-only.
pub(crate) const NC03_RESTORED_EVENT: &str = "BOOT_LEDGER_WITHOUT_NODE_STATE_RESERVATION_RESTORED";

/// The states of the register's LIVE offline session a drain hold's document belongs to — the one
/// definition: `DRAINING` (the session being delivered) or `OPEN` (the same session after the
/// drain was interrupted while the tax service could not be asked, bd `PRRO_GATE-e69` step 3 —
/// an offline document rests `SENDING` under an `OPEN` session only after an interrupt). Read by
/// [`is_drain_hold`], by `delivery_retry::check` (T1) and by `accepted_check::drain_held`.
pub(crate) const DRAIN_HOLD_SESSION_STATES: [&str; 2] = ["OPEN", "DRAINING"];

/// [`DRAIN_HOLD_SESSION_STATES`] as an SQL list, `('OPEN','DRAINING')` (compile-time constants
/// only — no user input).
pub(crate) fn drain_hold_session_states_sql() -> String {
    let quoted: Vec<String> = DRAIN_HOLD_SESSION_STATES
        .iter()
        .map(|s| format!("'{s}'"))
        .collect();
    format!("({})", quoted.join(","))
}

/// Slice E2 — "A DRAIN HOLD", the one definition, read by this resolver's scope check and by the
/// resend permit under its authority (`delivery_reservation::authorize_resend`): the held document
/// of `reservation_id` is OFFLINE-origin (`offline_fiscal_no` set) and a document of the
/// register's live offline session, `DRAINING` or `OPEN` ([`DRAIN_HOLD_SESSION_STATES`];
/// `ux_offline_active` allows one live session) — a document of the backlog the drain delivers,
/// whatever its type (the session's BEGIN, a sale, a return, service cash, a cash advance, a
/// shift open or a Z issued offline) — AND the stop over it sent no shift of the register to manual reconciliation (part 1's D1,
/// `delivery_resume::manual_reconciliation`). A drain escalates the shifts when it judges the
/// outcome one for a person (a definite refusal; or our own defect behind an answer it could not
/// use — the `WrapperBug` routing over a lost-answer leaf, which the reservation records as
/// `TransientRetry`): such a hold stays the operator's, and every op on such a register sends
/// nothing. The session's END is never one (an ONLINE issuance, no session on its row — it has its
/// own definition, [`is_held_session_end`]), nor is any online document. Reads only, on the
/// caller's connection.
pub(crate) async fn is_drain_hold(
    conn: &mut SqliteConnection,
    reservation_id: ReservationId,
) -> sqlx::Result<bool> {
    let row: Option<(bool, String)> = sqlx::query_as(&format!(
        "SELECT fd.offline_fiscal_no IS NOT NULL AND EXISTS ( \
                    SELECT 1 FROM offline_sessions os \
                     WHERE os.offline_session_id = fd.offline_session_id \
                       AND os.fiscal_number = dr.fiscal_number \
                       AND os.state IN {}), \
                dr.fiscal_number \
         FROM delivery_reservation dr \
         JOIN fiscal_documents fd \
           ON fd.document_id = dr.document_id AND fd.fiscal_number = dr.fiscal_number \
         WHERE dr.reservation_id = ?",
        drain_hold_session_states_sql()
    ))
    .bind(&reservation_id[..])
    .fetch_optional(&mut *conn)
    .await?;
    let Some((of_the_session_delivered, fiscal_number)) = row else {
        return Ok(false);
    };
    if !of_the_session_delivered {
        return Ok(false);
    }
    Ok(manual_reconciliation(conn, &fiscal_number).await?.none())
}

/// "THE HELD END OF THE LIVE SESSION", the one definition, beside [`is_drain_hold`] and never
/// overlapping it: `reservation_id` is a resting TRANSIENT hold ([`HELD_TRANSIENT_HOLD_FROM_WHERE`])
/// whose document is the END of the register's session being delivered — the row
/// `backlog_drain::session_end_request_id` names for its `DRAINING` session (an ONLINE issuance, so
/// no session on its row; an interrupt never leaves an END under an `OPEN` one) — AND the stop over
/// it sent no shift to manual reconciliation (as for a drain hold: a drain that escalated judged the
/// outcome one for a person). Read by this resolver's scope, by the resend permit under either
/// authority (`delivery_reservation::authorize_resend`), by «Передати ще раз»
/// (`delivery_retry::check`) and by the refusal of a "not accepted" ruling
/// (`operator_completion`). Reads only, on the caller's connection.
pub(crate) async fn is_held_session_end(
    conn: &mut SqliteConnection,
    reservation_id: ReservationId,
) -> sqlx::Result<bool> {
    let row: Option<(String, Vec<u8>, Option<DbOfflineSessionId>)> = sqlx::query_as(&format!(
        "SELECT dr.fiscal_number, fd.request_id, \
                (SELECT os.offline_session_id FROM offline_sessions os \
                  WHERE os.fiscal_number = dr.fiscal_number AND os.state = 'DRAINING') \
         {HELD_TRANSIENT_HOLD_FROM_WHERE} AND dr.reservation_id = ?"
    ))
    .bind(&reservation_id[..])
    .fetch_optional(&mut *conn)
    .await?;
    let Some((fiscal_number, request_id, Some(session))) = row else {
        return Ok(false);
    };
    if session_end_request_id(&fiscal_number, session.0).as_bytes()[..] != request_id[..] {
        return Ok(false);
    }
    Ok(manual_reconciliation(conn, &fiscal_number).await?.none())
}

/// What the tax service's latest check says about the held document.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Decision {
    /// The latest check IS the held document (content hash equal) and carries an id.
    Accept { server_fiscal_no: String },
    /// Anything else: the hold stays exactly as it is.
    Keep(KeepReason),
}

/// Why a hold is kept.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum KeepReason {
    /// The latest check is the held document's predecessor — not taken, or the tax service lags.
    Predecessor { actual_id: String },
    /// The latest check is neither the held document nor its predecessor.
    Foreign { actual_id: String },
    /// The latest check's content cannot be read (not an attached CMS): nothing learnt.
    Unreadable { actual_id: String },
    /// Ours by content, but with no id — there is no server fiscal number to stamp.
    NoFiscalId,
    /// The tax service has no check of this register, although this register's own chain has a
    /// document before the held one: a contradiction, for a person.
    NoChecks,
    /// The tax service has no check of this register, and the held document is the register's
    /// FIRST ([`HeldPredecessor::Nothing`]): for it "nothing" is the predecessor — not taken, or
    /// the tax service lags.
    NoChecksBeforeFirst,
    /// The probe got no check: no answer, an answer that does not decode, an error. Whether that
    /// says nothing or is an answer about the register is `says_nothing`'s to tell.
    Indeterminate { reason: String },
    /// E1a: the latest check was the predecessor; the resend got no answer.
    ResendUnanswered { detail: String },
    /// E1a: the latest check was the predecessor; the resend was answered with a refusal that is not
    /// our own `-12` (another code, a `-12` naming another hash or none, an OK without an id).
    ResendRefused { code: Option<i32>, detail: String },
    /// E1a: the resend was refused as a duplicate of our document, but the `lastChk` asked right
    /// after does not show our document (why: `after`). No acceptance without the id.
    DuplicateNotShown { after: Box<KeepReason> },
    /// E1a: the latest check was the predecessor, but the document has used its wire attempts.
    ResendAttemptsSpent { used: i64 },
    /// E1a: the latest check was the predecessor, but no resend was permitted (why: `why`).
    ResendNotPermitted { why: String },
    /// E1a: the latest check was the predecessor, but the newest attempt may still be in flight;
    /// a pass after `wait_secs` may resend.
    ResendTooSoon { wait_secs: i64 },
}

/// What stands before the held document in the register's own chain ([`held_predecessor`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HeldPredecessor {
    /// Its recorded `previous_hash` (P).
    Hash(Vec<u8>),
    /// Nothing: no `previous_hash`, and the ledger holds no document issued before it — the
    /// register's FIRST document.
    Nothing,
    /// No `previous_hash`, although the ledger holds an earlier issued document: a contradiction,
    /// never read as "first".
    Unknown,
}

impl HeldPredecessor {
    fn is(&self, hash: &[u8; 32]) -> bool {
        matches!(self, Self::Hash(p) if p.as_slice() == hash.as_slice())
    }
}

/// What stands before the held document `lnd` of `fiscal_number`, from its stored `previous_hash`
/// (`NULL` at genesis, where the signed XML carries an empty `<MAC></MAC>`) and the ledger. Asked
/// under the register's write lease, so nothing is issued in between. Reads only.
pub(crate) async fn held_predecessor(
    pool: &SqlitePool,
    fiscal_number: &str,
    lnd: i64,
    previous_hash: Option<Vec<u8>>,
) -> sqlx::Result<HeldPredecessor> {
    if let Some(hash) = previous_hash {
        return Ok(HeldPredecessor::Hash(hash));
    }
    if fiscal_documents::exists_issued_before(pool, fiscal_number, lnd).await? {
        return Ok(HeldPredecessor::Unknown);
    }
    Ok(HeldPredecessor::Nothing)
}

/// The XML inside a check's signed data, or `None` when it cannot be opened (not an attached CMS).
fn content_of(data_sign: &[u8]) -> Option<Vec<u8>> {
    prro_crypto::cms::signed_data::extract_econtent(data_sign).ok()
}

/// "AN ANSWER THAT SAYS NOTHING" about what the tax service holds — for a pass the same as no
/// answer at all ([`HeldResolution::last_chk_not_asked`]):
///
///   * no answer, or a body that does not decode;
///   * an error that settles nothing: an error status of the call (the server in front of the
///     service refused it), and the service's own `-3` / `-4` — it could not answer the question.
///     The class is the write path's own (`RetryClass::TransientRetry`), not a second list here;
///   * a latest check whose signed data cannot be opened.
///
/// Everything else is an answer: a check that opens, "no document of this register"
/// ([`ProbeOutcome::holds_no_document`]), and a code that speaks about the register or the request.
/// Read by this resolver and by the online convergence's chain proof of a `KVT1` document
/// (`online_convergence::complete_kvt1_held_by_newer_chain_check`).
pub(super) fn says_nothing(probe: &ProbeOutcome) -> bool {
    match probe {
        ProbeOutcome::TransportRetry { .. } | ProbeOutcome::DecodeEscalate { .. } => true,
        ProbeOutcome::Unexpected { class, .. } => *class == RetryClass::TransientRetry,
        ProbeOutcome::NotFound => false,
        ProbeOutcome::Match {
            ack: CheckAck { data_sign, .. },
        }
        | ProbeOutcome::Mismatch { data_sign, .. } => {
            !probe.holds_no_document() && content_of(data_sign).is_none()
        }
    }
}

/// The pure verdict. `held_unsigned_xml_sha256` is the held document's content hash (H),
/// `predecessor` what stands before it in the register's own chain.
pub fn decide(
    held_unsigned_xml_sha256: &[u8; 32],
    predecessor: &HeldPredecessor,
    probe: &ProbeOutcome,
) -> Decision {
    // The tax service holds no document of this register: exactly what it holds BEFORE the
    // register's first document. For any other document — a contradiction.
    if probe.holds_no_document() {
        return Decision::Keep(match predecessor {
            HeldPredecessor::Nothing => KeepReason::NoChecksBeforeFirst,
            HeldPredecessor::Hash(_) | HeldPredecessor::Unknown => KeepReason::NoChecks,
        });
    }
    let (id, data_sign) = match probe {
        ProbeOutcome::Match { ack } => (ack.id.as_str(), ack.data_sign.as_slice()),
        ProbeOutcome::Mismatch {
            actual_id,
            data_sign,
        } => (actual_id.as_str(), data_sign.as_slice()),
        // Answered above (`holds_no_document`).
        ProbeOutcome::NotFound => return Decision::Keep(KeepReason::NoChecks),
        ProbeOutcome::TransportRetry { reason } | ProbeOutcome::DecodeEscalate { reason } => {
            return Decision::Keep(KeepReason::Indeterminate {
                reason: reason.clone(),
            })
        }
        ProbeOutcome::Unexpected { dps_error, .. } => {
            return Decision::Keep(KeepReason::Indeterminate {
                reason: dps_error.clone(),
            })
        }
    };
    let Some(content) = content_of(data_sign) else {
        return Decision::Keep(KeepReason::Unreadable {
            actual_id: id.to_string(),
        });
    };
    let theirs: [u8; 32] = Sha256::digest(&content).into();
    if theirs == *held_unsigned_xml_sha256 {
        if id.trim().is_empty() {
            Decision::Keep(KeepReason::NoFiscalId)
        } else {
            Decision::Accept {
                server_fiscal_no: id.to_string(),
            }
        }
    } else if predecessor.is(&theirs) {
        Decision::Keep(KeepReason::Predecessor {
            actual_id: id.to_string(),
        })
    } else {
        Decision::Keep(KeepReason::Foreign {
            actual_id: id.to_string(),
        })
    }
}

/// What one resolution attempt did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HeldOutcome {
    /// Resolved `Accepted`; `document_state` is where the document rests afterwards (`ACK` once the
    /// convergence ran; `SENT` when it could not — an offline-origin document is the drain's).
    Accepted {
        server_fiscal_no: String,
        document_state: String,
    },
    /// The hold stays; the probe audit row is the record.
    Kept(KeepReason),
    /// Not a hold this slice resolves; the probe audit row is the record.
    NotEligible { why: &'static str },
    /// The completion refused (a concurrent resolution won the authority CAS) — nothing changed.
    Refused { error: String },
}

/// One attempt: the probe's evidence plus what was done with it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HeldResolution {
    pub evidence: HeldEvidence,
    pub outcome: HeldOutcome,
    /// E1a: the held document's real wire attempts after this pass (the first send included), of
    /// [`HELD_RESEND_MAX_WIRE_ATTEMPTS`].
    pub wire_attempts: i64,
    /// E1a: the verdict of the hold's latest `HELD_RESEND_RESULT`, if it was ever resent.
    pub last_resend_verdict: Option<String>,
    /// bd `PRRO_GATE-e69` step 3: the pass learnt nothing from its `lastChk`. Wider than its name:
    /// it could not be asked, or its answer says nothing about what the tax service holds
    /// ([`says_nothing`] — an answer that cannot be read is treated as no answer). Reported only —
    /// the supervisor's held-probe tick interrupts a drain stopped over its hold on it
    /// (`offline_sync::drain_interrupt`); the pass itself does not.
    pub last_chk_not_asked: bool,
}

/// One resolution attempt for a register. The caller holds the register's write lease
/// ([`crate::app::App::resolve_held_for_fn`]).
///
/// `Ok(None)`: nothing held — and no wire call was made.
pub async fn resolve_held_for_fn(
    pool: &SqlitePool,
    view: &RuntimeView<'_>,
    fiscal_number: &str,
) -> anyhow::Result<Option<HeldResolution>> {
    // The probe and its audit row, exactly as step 1 records them.
    let Some((evidence, probe)) =
        held_evidence_probe::run_tick_for_fn_observed(pool, view, fiscal_number).await?
    else {
        return Ok(None);
    };
    // bd `PRRO_GATE-e69` step 3: `lastChk` could not be asked, or its answer says nothing —
    // reported, nothing else (the supervisor decides about the mode). It answered and the drain is
    // interrupted over this hold — the classic stop first, in its own short transaction, then the
    // logic below exactly as it is: a register the tax service does not heal stays stopped, as
    // before.
    let last_chk_not_asked = says_nothing(&probe);
    if !last_chk_not_asked {
        crate::services::offline_sync::drain_interrupt::restore_stop(
            pool,
            fiscal_number,
            HELD_RESOLVER_ACTOR,
        )
        .await?;
    }
    let outcome = resolve_observed(pool, view, fiscal_number, &evidence, &probe).await?;
    // What the operator needs next to the verdict: attempts used, and what the last resend got.
    // ordering-justified: `audit_id` is the rowid alias — unique, so "latest" has one winner.
    let (wire_attempts, last_resend_verdict): (i64, Option<String>) = sqlx::query_as(
        "SELECT (SELECT COUNT(*) FROM transport_trace tt \
                   JOIN delivery_reservation dr ON dr.document_id = tt.document_id \
                  WHERE lower(hex(dr.reservation_id)) = ? AND tt.is_probe = 0), \
                (SELECT json_extract(event_payload_json, '$.verdict') FROM audit_log \
                  WHERE event_type = ? AND entity_id = ? ORDER BY audit_id DESC LIMIT 1)",
    )
    .bind(&evidence.reservation_id_hex)
    .bind(HELD_RESEND_RESULT_EVENT)
    .bind(&evidence.reservation_id_hex)
    .fetch_one(pool)
    .await?;
    Ok(Some(HeldResolution {
        evidence,
        outcome,
        wire_attempts,
        last_resend_verdict,
        last_chk_not_asked,
    }))
}

async fn resolve_observed(
    pool: &SqlitePool,
    view: &RuntimeView<'_>,
    fiscal_number: &str,
    evidence: &HeldEvidence,
    probe: &ProbeOutcome,
) -> anyhow::Result<HeldOutcome> {
    // Re-read the hold with what the verdict needs: the same predicate the probe used, shared with
    // the resend permit (`authorize_resend`).
    #[allow(clippy::type_complexity)]
    let row: Option<(Vec<u8>, Vec<u8>, String, Option<Vec<u8>>, Option<Vec<u8>>)> =
        sqlx::query_as(&format!(
            "SELECT dr.reservation_id, fd.document_id, fd.doc_type, fd.unsigned_xml_sha256, \
                    fd.previous_hash \
             {HELD_TRANSIENT_HOLD_FROM_WHERE} AND dr.fiscal_number = ? LIMIT 1"
        ))
        .bind(fiscal_number)
        .fetch_optional(pool)
        .await?;
    let Some((reservation_blob, doc_blob, doc_type, unsigned_sha, previous_hash)) = row else {
        return Ok(HeldOutcome::NotEligible {
            why: "the hold no longer rests",
        });
    };
    if hex_lower(&reservation_blob) != evidence.reservation_id_hex {
        return Ok(HeldOutcome::NotEligible {
            why: "the hold changed under the probe",
        });
    }
    let reservation_id: ReservationId = reservation_blob
        .as_slice()
        .try_into()
        .map_err(|_| anyhow::anyhow!("reservation_id != 16 bytes"))?;
    // Slice E2: a drain hold is the resolver's whatever its type, and so is the held END of the
    // session being delivered; any other hold only of these types.
    let (drain_hold, held_end) = {
        let mut conn = pool.acquire().await?;
        (
            is_drain_hold(&mut conn, reservation_id).await?,
            is_held_session_end(&mut conn, reservation_id).await?,
        )
    };
    if !drain_hold && !held_end && !AUTO_RESOLVABLE_DOC_TYPES.contains(&doc_type.as_str()) {
        return Ok(HeldOutcome::NotEligible {
            why: "document type is operator-only (an online SHIFT_CLOSE, a session's END whose \
                  shift is in manual reconciliation)",
        });
    }
    // A hold of the delivery: a verdict for a person over it is marked.
    let of_the_delivery = drain_hold || held_end;
    let nc03: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM audit_log WHERE event_type = ? AND entity_id = ? \
           AND json_extract(event_payload_json, '$.restored_reservation_id') = ?)",
    )
    .bind(NC03_RESTORED_EVENT)
    .bind(fiscal_number)
    .bind(&evidence.reservation_id_hex)
    .fetch_one(pool)
    .await?;
    if nc03 {
        return Ok(HeldOutcome::NotEligible {
            why: "node_state was rebuilt at boot around this hold (NC-03) — operator-only",
        });
    }
    let Some(h) = unsigned_sha.and_then(|v| <[u8; 32]>::try_from(v.as_slice()).ok()) else {
        return Ok(HeldOutcome::NotEligible {
            why: "the held document has no content hash",
        });
    };

    let doc_arr: [u8; 16] = doc_blob
        .as_slice()
        .try_into()
        .map_err(|_| anyhow::anyhow!("document_id != 16 bytes"))?;
    let document_id = DocumentId::from_bytes(doc_arr);

    let predecessor = held_predecessor(pool, fiscal_number, evidence.lnd, previous_hash).await?;
    let (server_fiscal_no, proof) = match decide(&h, &predecessor, probe) {
        Decision::Accept { server_fiscal_no } => (server_fiscal_no, PROOF_LAST_CHK),
        // E1a: the tax service shows its latest check is our predecessor — or, for the register's
        // first document, that it holds none: it does not hold the held document. Only this earns
        // a resend.
        Decision::Keep(KeepReason::Predecessor { .. } | KeepReason::NoChecksBeforeFirst) => {
            // An online shift open / Z (a drain hold's shift moves at the drain's finalize).
            let moves_the_shift =
                !drain_hold && matches!(doc_type.as_str(), "SHIFT_OPEN" | "Z_REPORT");
            match resend_arm(
                pool,
                view,
                reservation_id,
                &h,
                &predecessor,
                moves_the_shift,
            )
            .await?
            {
                Ok(accepted) => accepted,
                Err(reason) => return kept(pool, reservation_id, of_the_delivery, reason).await,
            }
        }
        Decision::Keep(reason) => return kept(pool, reservation_id, of_the_delivery, reason).await,
    };

    if let Err(e) = accept_held_with_proof(
        pool,
        fiscal_number,
        reservation_id,
        &server_fiscal_no,
        &h,
        evidence.lnd,
        proof,
    )
    .await
    {
        tracing::warn!(
            target: "prro::services::reconciliation::held_resolution",
            fiscal_number,
            error = %e,
            "held resolution refused at the completion — nothing changed"
        );
        return Ok(HeldOutcome::Refused {
            error: e.to_string(),
        });
    }

    if drain_hold {
        resume_after_drain_hold(pool, fiscal_number).await;
    }
    let document_state = converge_after_accept(pool, view, fiscal_number, document_id).await?;
    Ok(HeldOutcome::Accepted {
        server_fiscal_no,
        document_state,
    })
}

/// The audit `event_type` (WARNING, entity `delivery_reservation`, once per reservation) of a pass
/// over a hold of the delivery (a drain hold, the session's held END) that ended in a verdict for a
/// person: the tax service's latest check is neither the held document nor its predecessor (a
/// foreign tip), or it holds no document at all of a register with history (bd
/// `PRRO_GATE-e69` step 3, review round R1). An answer that cannot be read is no verdict and marks
/// nothing; a mark written before that rule stays. A definite refusal of a resend is already recorded
/// by the resend's own `HELD_RESEND_RESULT` row (verdict `Refused`) and gets no second row. Read
/// by [`hold_needs_a_person`].
pub const HELD_NEEDS_A_PERSON_EVENT: &str = "HELD_NEEDS_A_PERSON";

/// The reasons a pass keeps a hold for a PERSON (review round R1): what the tax service SAID — a
/// foreign tip, "no document" about a register with history — and the same shown by the `lastChk`
/// asked after a resend refused as a copy. Not "the attempts are spent" (nothing was refused), not
/// a lagging or missing answer, not one that cannot be read ([`says_nothing`]): the mark ends the
/// interrupts of this hold for good, and nothing was learnt.
fn needs_a_person(reason: &KeepReason) -> bool {
    match reason {
        KeepReason::Foreign { .. } | KeepReason::NoChecks => true,
        KeepReason::DuplicateNotShown { after } => needs_a_person(after),
        _ => false,
    }
}

/// The hold stays for `reason`; over a hold of the delivery (a drain hold, the session's held END)
/// a reason for a person is marked, once per reservation ([`HELD_NEEDS_A_PERSON_EVENT`]), in one
/// short transaction — the mark that ends the interrupts for a drain hold
/// (`offline_sync::drain_interrupt`, I6; under an END there are none).
async fn kept(
    pool: &SqlitePool,
    reservation_id: ReservationId,
    of_the_delivery: bool,
    reason: KeepReason,
) -> anyhow::Result<HeldOutcome> {
    if of_the_delivery && needs_a_person(&reason) {
        let entity = hex_lower(&reservation_id);
        let payload = serde_json::json!({
            "reservation_id": entity,
            "reason": format!("{reason:?}"),
        })
        .to_string();
        with_immediate(pool, move |tx| {
            Box::pin(async move {
                let marked: bool = sqlx::query_scalar(
                    "SELECT EXISTS(SELECT 1 FROM audit_log WHERE entity_type = 'delivery_reservation' \
                       AND entity_id = ? AND event_type = ?)",
                )
                .bind(&entity)
                .bind(HELD_NEEDS_A_PERSON_EVENT)
                .fetch_one(&mut **tx)
                .await?;
                if !marked {
                    audit_log::append_tx(
                        tx,
                        "delivery_reservation",
                        &entity,
                        HELD_NEEDS_A_PERSON_EVENT,
                        Severity::Warning,
                        Some(HELD_RESOLVER_ACTOR),
                        Some(&payload),
                    )
                    .await?;
                }
                Ok::<(), anyhow::Error>(())
            })
        })
        .await?;
    }
    Ok(HeldOutcome::Kept(reason))
}

/// Review round R1 — has the tax service ever answered about THIS reservation with a verdict for
/// a person: the resolver's [`HELD_NEEDS_A_PERSON_EVENT`] mark, or a definite refusal of a resend
/// of its bytes (the resend's `HELD_RESEND_RESULT` row with verdict `Refused` — the resolver's or
/// the operator's)? Monotone for the reservation's life. Reads only, on the caller's connection.
pub(crate) async fn hold_needs_a_person(
    conn: &mut SqliteConnection,
    reservation_id: ReservationId,
) -> sqlx::Result<bool> {
    sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM audit_log \
          WHERE entity_type = 'delivery_reservation' AND entity_id = ? \
            AND (event_type = ? \
                 OR (event_type = ? AND json_extract(event_payload_json, '$.verdict') = 'Refused')))",
    )
    .bind(hex_lower(&reservation_id))
    .bind(HELD_NEEDS_A_PERSON_EVENT)
    .bind(HELD_RESEND_RESULT_EVENT)
    .fetch_one(&mut *conn)
    .await
}

/// Slice E2 — after a drain hold's acceptance, what the operator's «Передати ще раз» does after
/// its acceptance and nothing more: part 1's resume (`delivery_resume::resume_after_ruling`, the
/// resolver as the actor). For a drain hold it is always the quiet no-op (D1, no row): by
/// [`is_drain_hold`] no shift of the register is in manual reconciliation, and nothing else can
/// write under the register's lease. The acceptance stands whatever it answers: a refusal writes
/// its own row, a fault is logged, and `prro admin resume-delivery` remains.
async fn resume_after_drain_hold(pool: &SqlitePool, fiscal_number: &str) {
    let resumed = resume_after_ruling(
        pool,
        fiscal_number,
        Some(HELD_RESOLVER_ACTOR),
        &crate::services::time_budget::SystemClock,
    )
    .await;
    if let Err(e) = resumed {
        tracing::warn!(
            target: "prro::services::reconciliation::held_resolution",
            fiscal_number,
            error = %e,
            "delivery not resumed after the resolver's acceptance — prro admin resume-delivery"
        );
    }
}

/// `HELD_AUTO_RESOLVED.proof`: `lastChk` showed our document.
pub(crate) const PROOF_LAST_CHK: &str = "last_chk";
/// `HELD_AUTO_RESOLVED.proof`: the resend was answered with an id.
pub(crate) const PROOF_RESEND_ANSWER: &str = "resend_answer";
/// `HELD_AUTO_RESOLVED.proof`: the resend was refused as a duplicate of our document and the
/// `lastChk` asked right after showed our document, with its id.
pub(crate) const PROOF_RESEND_DUPLICATE_REFUSAL: &str = "resend_duplicate_refusal";
/// `HELD_AUTO_RESOLVED.proof`: the resend of an online shift open / Z was refused over the shift's
/// state ([`SHIFT_STATE_REFUSALS`]) and the `lastChk` asked right after showed our document, with
/// its id.
const PROOF_RESEND_SHIFT_STATE_REFUSAL: &str = "resend_shift_state_refusal";

/// E1a — the resend arm, entered only on `Keep(Predecessor)` or `Keep(NoChecksBeforeFirst)`.
/// `Ok(Ok((id, proof)))`: accept with that id; `Ok(Err(reason))`: the hold stays.
/// `moves_the_shift`: the document is an online shift open / Z.
async fn resend_arm(
    pool: &SqlitePool,
    view: &RuntimeView<'_>,
    reservation_id: ReservationId,
    held_unsigned_xml_sha256: &[u8; 32],
    predecessor: &HeldPredecessor,
    moves_the_shift: bool,
) -> anyhow::Result<Result<(String, &'static str), KeepReason>> {
    // The scope gates (document type and online origin — or a drain hold, slice E2 — and NC-03)
    // live in the permit itself (`delivery_reservation::authorize_resend` under the resolver's
    // authority), so every resend under this authority meets them.
    let verdict = stage_send::resend_held(
        pool,
        view.dps,
        reservation_id,
        &ResendAuthority::held_resolver(),
    )
    .await?;
    Ok(match verdict {
        ResendVerdict::Accepted { server_fiscal_no } => Ok((server_fiscal_no, PROOF_RESEND_ANSWER)),
        ResendVerdict::AlreadyHeld => {
            // The refusal names our document as the tax service's tip, but carries no id. Ask
            // `lastChk` once more; only our document, with its id, resolves.
            let again = last_chk_probe::probe(view.dps, view.fn_sign, "").await;
            match decide(held_unsigned_xml_sha256, predecessor, &again) {
                Decision::Accept { server_fiscal_no } => {
                    Ok((server_fiscal_no, PROOF_RESEND_DUPLICATE_REFUSAL))
                }
                Decision::Keep(after) => Err(KeepReason::DuplicateNotShown {
                    after: Box::new(after),
                }),
            }
        }
        ResendVerdict::Unanswered { detail } => Err(KeepReason::ResendUnanswered { detail }),
        ResendVerdict::Refused { code, detail }
            if moves_the_shift && code.is_some_and(|c| SHIFT_STATE_REFUSALS.contains(&c)) =>
        {
            // The shift may already stand where this document moves it — because the tax service
            // took the first send. The refusal itself proves neither that nor the contrary: only
            // `lastChk` showing our document, with its id, resolves; otherwise it is a definite
            // refusal like any other.
            let again = last_chk_probe::probe(view.dps, view.fn_sign, "").await;
            match decide(held_unsigned_xml_sha256, predecessor, &again) {
                Decision::Accept { server_fiscal_no } => {
                    Ok((server_fiscal_no, PROOF_RESEND_SHIFT_STATE_REFUSAL))
                }
                Decision::Keep(_) => Err(KeepReason::ResendRefused { code, detail }),
            }
        }
        ResendVerdict::Refused { code, detail } => Err(KeepReason::ResendRefused { code, detail }),
        ResendVerdict::AttemptsSpent { used } => Err(KeepReason::ResendAttemptsSpent { used }),
        ResendVerdict::TooSoon { wait_secs } => Err(KeepReason::ResendTooSoon { wait_secs }),
        ResendVerdict::NotPermitted { why } => Err(KeepReason::ResendNotPermitted { why }),
    })
}

/// The write: the operator-completion orchestrator with `Accepted { server_fiscal_no }` plus the
/// `HELD_AUTO_RESOLVED` audit row, in ONE `BEGIN IMMEDIATE`. Any refusal rolls the whole thing back.
///
/// Public so the race with an operator can be pinned directly: called for a reservation the operator
/// already resolved, it fails on the completion's authority / `PENDING_APPLY` check and changes nothing.
pub async fn accept_held(
    pool: &SqlitePool,
    fiscal_number: &str,
    reservation_id: ReservationId,
    server_fiscal_no: &str,
    content_sha256: &[u8; 32],
    lnd: i64,
) -> Result<CompletionResult, OperatorCompletionError> {
    accept_held_with_proof(
        pool,
        fiscal_number,
        reservation_id,
        server_fiscal_no,
        content_sha256,
        lnd,
        PROOF_LAST_CHK,
    )
    .await
}

/// [`accept_held`], recording which evidence carried the fiscal number (`proof`).
async fn accept_held_with_proof(
    pool: &SqlitePool,
    fiscal_number: &str,
    reservation_id: ReservationId,
    server_fiscal_no: &str,
    content_sha256: &[u8; 32],
    lnd: i64,
    proof: &'static str,
) -> Result<CompletionResult, OperatorCompletionError> {
    accept_with_tax_service_id(
        pool,
        fiscal_number,
        reservation_id,
        server_fiscal_no,
        content_sha256,
        lnd,
        proof,
        Some(HELD_RESOLVER_ACTOR),
        HELD_AUTO_RESOLVED_EVENT,
    )
    .await
}

/// THE acceptance of a held document with the tax service's OWN id (from `lastChk` or the answer
/// to a resend): the operator-completion orchestrator with `Accepted { server_fiscal_no }`, its
/// `OPERATOR_COMPLETION` row carrying `actor`, plus one `event` row saying where the id came from
/// (`proof`), both of the severity `actor` earns ([`resolution_severity`]), in ONE
/// `BEGIN IMMEDIATE`; any refusal rolls the whole thing back. The held
/// resolver's (actor [`HELD_RESOLVER_ACTOR`], [`HELD_AUTO_RESOLVED_EVENT`]) and the operator's
/// «Передати ще раз» (`delivery_retry`) — the same completion.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn accept_with_tax_service_id(
    pool: &SqlitePool,
    fiscal_number: &str,
    reservation_id: ReservationId,
    server_fiscal_no: &str,
    content_sha256: &[u8; 32],
    lnd: i64,
    proof: &'static str,
    actor: Option<&str>,
    event: &'static str,
) -> Result<CompletionResult, OperatorCompletionError> {
    let sfn = server_fiscal_no.to_string();
    let actor_owned = actor.map(str::to_string);
    let payload = serde_json::json!({
        "fiscal_number": fiscal_number,
        "reservation_id": hex_lower(&reservation_id),
        "lnd": lnd,
        "verdict": "OurDocument",
        "proof": proof,
        "unsigned_xml_sha256": hex_lower(content_sha256),
        "tax_service_id": server_fiscal_no,
    })
    .to_string();
    let entity = hex_lower(&reservation_id);
    let result = with_immediate(pool, move |tx| {
        Box::pin(async move {
            let result = complete_operator_resolution_as(
                tx,
                reservation_id,
                OperatorResolution::Accepted { fiscal_number: sfn },
                actor_owned.as_deref(),
            )
            .await?;
            audit_log::append_tx(
                tx,
                "delivery_reservation",
                &entity,
                event,
                resolution_severity(actor_owned.as_deref()),
                actor_owned.as_deref(),
                Some(&payload),
            )
            .await
            .map_err(|e| OperatorCompletionError::Db(e.to_string()))?;
            Ok::<_, anyhow::Error>(result)
        })
    })
    .await;
    result.map_err(|e| match e.downcast::<OperatorCompletionError>() {
        Ok(oce) => oce,
        Err(other) => OperatorCompletionError::Db(other.to_string()),
    })
}

/// After an `Accepted` resolution, drive that ONE document on to `ACK` with the online-convergence
/// arms, before the register can trade again (the caller holds its write lease, or the service is
/// stopped). Shared by the automatic path and the CLI's `resolve-operator-pending`.
///
/// An offline-origin document is left to the drain (its node is `GOING_ONLINE`); a failed
/// convergence is logged and leaves the document where it is — the resolution is committed and the
/// runtime convergence tick retries. Returns the document's state afterwards.
pub async fn converge_after_accept(
    pool: &SqlitePool,
    view: &RuntimeView<'_>,
    fiscal_number: &str,
    document_id: DocumentId,
) -> anyhow::Result<String> {
    let offline: Option<Option<i64>> =
        sqlx::query_scalar("SELECT offline_fiscal_no FROM fiscal_documents WHERE document_id = ?")
            .bind(&document_id.as_bytes()[..])
            .fetch_optional(pool)
            .await?;
    if matches!(offline, Some(None)) {
        if let Err(e) =
            online_convergence::converge_document(pool, view, fiscal_number, document_id).await
        {
            tracing::warn!(
                target: "prro::services::reconciliation::held_resolution",
                fiscal_number,
                error = ?e,
                "convergence after an Accepted resolution failed; the runtime tick retries"
            );
        }
    }
    let state: String =
        sqlx::query_scalar("SELECT state FROM fiscal_documents WHERE document_id = ?")
            .bind(&document_id.as_bytes()[..])
            .fetch_one(pool)
            .await?;
    Ok(state)
}

/// [`converge_after_accept`] for a reservation id (the CLI knows the reservation, not the document).
pub async fn converge_after_accept_for_reservation(
    pool: &SqlitePool,
    view: &RuntimeView<'_>,
    fiscal_number: &str,
    reservation_id: ReservationId,
) -> anyhow::Result<String> {
    let doc: Vec<u8> =
        sqlx::query_scalar("SELECT document_id FROM delivery_reservation WHERE reservation_id = ?")
            .bind(&reservation_id[..])
            .fetch_one(pool)
            .await?;
    let arr: [u8; 16] = doc
        .as_slice()
        .try_into()
        .map_err(|_| anyhow::anyhow!("document_id != 16 bytes"))?;
    converge_after_accept(pool, view, fiscal_number, DocumentId::from_bytes(arr)).await
}

fn hex_lower(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}
