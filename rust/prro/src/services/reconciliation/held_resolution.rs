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
//! a code request is refused while a reservation is active. What the latest check is to the held
//! document is the ONE reading of the tax service's answer ([`tax_answer`]: the content first, the
//! id only where the content gives nothing); [`decide`] says what this resolver does with it:
//!
//!   * [`Reading::This`] — the held document itself: the only proof, and the only one that resolves
//!     ([`Decision::Accept`], with the tax service's own id as the server fiscal number);
//!   * [`Reading::Predecessor`], or nothing at all before the register's first document — the resend
//!     arm, below;
//!   * the answer is BEHIND ([`Reading::is_behind`]: "no document" of a register with history, an
//!     older document of ours, a code request already followed by a document of ours) — it says
//!     nothing about the held document: the hold stays, is asked about again, is nobody's to rule
//!     on, and for the interrupted drain (below) it is no answer;
//!   * no answer, or one that says nothing ([`Reading::is_no_answer`]) — the same;
//!   * our own code request whose answer was lost, over a receipt signed without it — a section of
//!     its own below;
//!   * anything else (a foreign check, another document or code request of ours) — the hold stays, a
//!     person's.
//!
//! Every kept hold rests exactly as it was (the [`super::held_evidence_probe`] audit row stays the
//! record). There is NO `NotAccepted` in this slice: "the latest check is our predecessor" might be
//! a lagging tax service.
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
//!     open", `-15` "no open shift") → the same: `lastChk` once more (below). Both are
//!     [`resend_arm`]'s, shared with the operator's «Передати ще раз»;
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
//! empty `<MAC></MAC>`) and the ledger holds no document issued before it (`tax_answer::Before`).
//! What the tax service shows before it is "no document of this register" — `NotFound`, or the real
//! service's OK with neither id nor content (`tax_answer::Raw::Empty`) — and for exactly
//! that document the answer leads where "the predecessor" leads: the resend arm, with every rule
//! above. For a document that has history before it, "no document" contradicts the ledger: the
//! answer is behind ([`KeepReason::NoChecks`]), the hold stays and is asked about again. In life the
//! first document of a new register is an online shift open.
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
//! ## A receipt behind our own code request (bd `PRRO_GATE-7xpb`)
//!
//! A code request whose answer was lost may have been processed all the same: then it is a link of
//! the tax service's chain, and a receipt signed before the gateway learnt that stands on what was
//! there before the request. Its own answer lost too, the register stops, and the latest check is
//! the request — neither the receipt nor its predecessor. Of an online receipt
//! ([`SOLD_OVER_DOC_TYPES`]; never a shift open or a Z) that [`signed_before_the_request`] finds
//! behind it, the resolver sends the same bytes once more, through the same door and under the same
//! permit, cap and gap, the seed untouched: the tax service itself has to say what became of it.
//!
//!   * taken → accepted, as after any resend;
//!   * `-12` with BOTH hashes of this very case ([`refused_behind`]) → the definite refusal a first
//!     send would have had: [`refuse_behind_own_request`], one transaction — the receipt `REJECTED`,
//!     the register out of the stop, the request confirmed (left to the drain's re-chain when
//!     offline documents stand over the receipt). The receipt was never registered, and the cash
//!     program rings it again under a new key;
//!   * any other answer → a person's, and nothing more is sent by itself;
//!   * no answer → no verdict: another attempt after the gap, within the cap.
//!
//! The answer is on record (`HELD_RESEND_RESULT`) before anything acts on it, so a pass after a
//! crash between the two acts on the record ([`resends_said`]) and sends nothing.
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
//! **Answered `-13`** (bd `PRRO_GATE-6ax5`): "this register is not registered" says nothing about
//! the document, so a document of the drain answered so — the session's END too — rests in the same
//! relation as after a lost answer and is settled by the same rules
//! (`delivery_reservation::held_as_not_registered`). The answer counts as an attempt that left. A
//! resend answered `-13` got no answer (`stage_send::resend_verdict`), never a person's verdict; a
//! `lastChk` answered `-13` is no answer either. While the suspicion stands
//! (`registration_check::suspicion_stands`) nothing is sent again, and the register sells offline
//! over the hold ([`nothing_may_be_sent_for`]); a document the tax service shows is accepted as ever.
//!
//! A hold of any other DEFINITE refusal is never this resolver's: its SELECT is the transient
//! relation. Nor is a transient one whose drain stop escalated a shift (the drain judged it one for a person — our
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
//! (never an answer that cannot be read or is behind) marked as over a drain hold
//! ([`HELD_NEEDS_A_PERSON_EVENT`]). After the acceptance — this resolver's, «Передати ще раз»'s or
//! a person's `Accepted` — the END rests `SENT` and the register
//! goes `STOP_MODE → GOING_ONLINE`; the drain's next tick finalizes over the issued END (its
//! crash-recovery path: session `CLOSED`, the shifts moved, node `ONLINE`), and the online
//! convergence takes the END to `ACK`. A person's `NotAccepted` of such an END is refused
//! (`operator_completion`): the tax service may have taken it, and it is sent again. An END whose
//! stop DID escalate a shift (a definite refusal; the `WrapperBug` routing) stays the operator's.
//!
//! ## While the tax service cannot be asked (bd `PRRO_GATE-e69` step 3)
//!
//! The register sells offline while the tax service cannot be asked; once it answers something
//! that can be read, today's rules apply unchanged. An answer that says nothing about what the tax
//! service holds ([`Reading::is_no_answer`]: an error status of the call, `-3` / `-4`, a body that
//! does not decode, a check that cannot be opened under an id that is not ours), and one that is
//! behind ([`Reading::is_behind`]), is no answer: it neither stops the register nor marks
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
//! predecessor is proven by `lastChk`, read as here), or an online transient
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
//! * Scope: holds the tax service is waited for only (the probe's own SELECT,
//!   `HELD_TRANSIENT_HOLD_FROM_WHERE`), and of those only sales, returns,
//!   service in/out, cash advance, shift opens and Z reports — and, slice E2, a drain hold of any
//!   type, and the held END of the session being delivered. An online `SHIFT_CLOSE`, a session's END
//!   whose stop escalated a shift, an offline document
//!   outside the session being delivered or under a drain stop that escalated a shift, a register
//!   whose `node_state` was rebuilt at boot (NC-03, operator-only) and a document without a content
//!   hash are left to the operator.
//! * A race with the operator is settled by the completion's own authority CAS (generation + active
//!   pointer + `PENDING_APPLY`): the second resolution fails and its transaction rolls back.

use std::time::Duration;

use sqlx::{SqliteConnection, SqlitePool};

use super::delivery_resume::{
    manual_reconciliation, resume_after_ruling, shifts_let_the_session_finish,
};
use super::held_evidence_probe::{self, HeldEvidence};
use super::online_convergence;
use super::operator_completion::{complete_operator_resolution_as, OperatorCompletionError};
use super::runtime::RuntimeView;
use super::tax_answer::{self, Asked, Content, Raw, Reading, RequestState, Subject, Why};
use super::tax_answer_rows::{read_and_record, About};
use crate::db::models::enums::Severity;
use crate::db::models::ids::DocumentId;
use crate::db::repositories::delivery_reservation::{
    refuse_held_tx, CompletionResult, OperatorResolution, ResendAuthority, ReservationId,
    HELD_TRANSIENT_HOLD_FROM_WHERE,
};
use crate::db::repositories::fiscal_documents::NAMED_BY_A_STANDING_Z_SQL;
use crate::db::repositories::{audit_log, ingress_inbox};
use crate::db::tx::with_immediate;
use crate::db::types::DbOfflineSessionId;
use crate::services::offline_sync::offline_code_replenish::{self, Ambiguity, RequestedBy};
use crate::services::offline_sync::session_end;
use crate::services::registration_check;
use crate::services::write_path::mac_recovery;
use crate::services::write_path::stage_send::{self, ResendVerdict};
use crate::transports::dps::channel::DpsChannel;
use crate::transports::dps::dto::CheckSignBlob;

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

/// A document whose acceptance moves the shift now: an online shift open / Z (an offline one's
/// shift moves at the drain's finalize). [`SHIFT_STATE_REFUSALS`] speak of these only.
pub(crate) fn moves_the_shift(online: bool, doc_type: &str) -> bool {
    online && matches!(doc_type, "SHIFT_OPEN" | "Z_REPORT")
}

/// The NC-03 marker: boot rebuilt the register's `node_state` around this reservation. Operator-only.
pub(crate) const NC03_RESTORED_EVENT: &str = "BOOT_LEDGER_WITHOUT_NODE_STATE_RESERVATION_RESTORED";

/// The states of the register's LIVE offline session a drain hold's document belongs to — the one
/// definition: `DRAINING` (the session being delivered) or `OPEN` (the same session after the
/// drain was interrupted while the tax service could not be asked, bd `PRRO_GATE-e69` step 3 —
/// an offline document rests `SENDING` under an `OPEN` session only after an interrupt). Read by
/// [`is_drain_hold`] and by `delivery_retry::check` (T1).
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
/// whose document is the END of the register's session being delivered — the one
/// `session_end::of_session` names for its `DRAINING` session (an ONLINE issuance, so
/// no session on its row; an interrupt never leaves an END under an `OPEN` one) — AND the stop over
/// it sent no shift to manual reconciliation (as for a drain hold: a drain that escalated judged the
/// outcome one for a person), or the shift was there BEFORE the END was sent: the session is finished
/// beside a shift whose own document a ruling cancelled
/// (`delivery_resume::session_to_finish_beside_the_shift`, which knows an END the drain stopped over
/// by its row). Read by this resolver's scope, by the resend permit under either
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
    let end = session_end::of_session(conn, &fiscal_number, session.0).await?;
    if end.is_none_or(|end| end.request_id.as_bytes()[..] != request_id[..]) {
        return Ok(false);
    }
    shifts_let_the_session_finish(conn, &fiscal_number).await
}

/// The types of an ONLINE document over whose resting hold the register sells offline while the tax
/// service cannot be asked (bd `PRRO_GATE-hdgz`): a sale, a return, service cash in and out, the
/// cash advance to a card. A shift's opening or closing document is not here: the shift itself
/// waits for it. The same receipts are taken out when refused behind our own code request (module
/// docs).
const SOLD_OVER_DOC_TYPES: &[&str] = &[
    "SELL",
    "RETURN",
    "SERVICE_IN",
    "SERVICE_OUT",
    "CASH_ADVANCE_EPZ",
];

/// Did boot rebuild the register's `node_state` around this reservation (NC-03)? Reads only.
pub(crate) async fn is_restored_hold(
    conn: &mut SqliteConnection,
    fiscal_number: &str,
    reservation_id: ReservationId,
) -> sqlx::Result<bool> {
    sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM audit_log WHERE event_type = ? AND entity_id = ? \
           AND json_extract(event_payload_json, '$.restored_reservation_id') = ?)",
    )
    .bind(NC03_RESTORED_EVENT)
    .bind(fiscal_number)
    .bind(hex_lower(&reservation_id))
    .fetch_one(&mut *conn)
    .await
}

/// A resting hold that waits for the TAX SERVICE, not for a person.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct WaitingHold {
    pub(crate) reservation_id: ReservationId,
    /// Its document's id (`fiscal_documents.document_id`).
    pub(crate) document: Vec<u8>,
    /// An online document the register may sell offline over ([`SOLD_OVER_DOC_TYPES`]).
    pub(crate) sold_over: bool,
}

/// THE hold of `fiscal_number` the held resolver may still settle by itself, whatever the node's
/// mode: the resting TRANSIENT hold ([`HELD_TRANSIENT_HOLD_FROM_WHERE`]) of a document it resolves
/// (a drain hold — [`is_drain_hold`]; the session's held END — [`is_held_session_end`]; an online one
/// of [`AUTO_RESOLVABLE_DOC_TYPES`] with no shift of the register in manual reconciliation), not
/// restored by boot ([`is_restored_hold`]) and with no verdict for a person
/// ([`hold_needs_a_person`]). `None` — no hold, or a person's. Reads only, on the caller's
/// connection.
pub(crate) async fn hold_waits_for_the_tax_service(
    conn: &mut SqliteConnection,
    fiscal_number: &str,
) -> sqlx::Result<Option<WaitingHold>> {
    let row: Option<(Vec<u8>, Vec<u8>, String, bool)> = sqlx::query_as(&format!(
        "SELECT dr.reservation_id, fd.document_id, fd.doc_type, fd.offline_fiscal_no IS NULL \
         {HELD_TRANSIENT_HOLD_FROM_WHERE} AND dr.fiscal_number = ? LIMIT 1"
    ))
    .bind(fiscal_number)
    .fetch_optional(&mut *conn)
    .await?;
    let Some((reservation, document, doc_type, online)) = row else {
        return Ok(None);
    };
    let Ok(reservation_id) = ReservationId::try_from(reservation.as_slice()) else {
        return Ok(None);
    };
    let resolved_here = match online && AUTO_RESOLVABLE_DOC_TYPES.contains(&doc_type.as_str()) {
        true => manual_reconciliation(conn, fiscal_number).await?.none(),
        false => {
            is_drain_hold(conn, reservation_id).await?
                || is_held_session_end(conn, reservation_id).await?
        }
    };
    if !resolved_here
        || is_restored_hold(conn, fiscal_number, reservation_id).await?
        || hold_needs_a_person(conn, reservation_id).await?
    {
        return Ok(None);
    }
    Ok(Some(WaitingHold {
        reservation_id,
        document,
        sold_over: online && SOLD_OVER_DOC_TYPES.contains(&doc_type.as_str()),
    }))
}

/// What is done with the held document on the tax service's answer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Decision {
    /// The latest check IS the held document and carries an id.
    Accept { server_fiscal_no: String },
    /// Anything else: the hold stays exactly as it is.
    Keep(KeepReason),
}

/// Why a hold is kept.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum KeepReason {
    /// The latest check is the held document's predecessor — not taken, or the tax service lags.
    Predecessor { actual_id: String },
    /// The latest check is nothing of ours: a person's.
    Foreign { actual_id: String },
    /// The latest check is of ours, but neither the held document, nor what stands before it, nor
    /// older than that (`reading` says what it is): a person's.
    AnotherOfOurs { actual_id: String, reading: Reading },
    /// The latest check is older than what the ledger proves the tax service has taken before the
    /// held document: the answer is behind, nothing learnt.
    AnswerBehind { actual_id: String, reading: Reading },
    /// The latest check's content cannot be read (not an attached CMS), under an id that is not
    /// ours: nothing learnt.
    Unreadable { actual_id: String },
    /// Ours by content, but with no id — there is no server fiscal number to stamp.
    NoFiscalId,
    /// The tax service has no check of this register, although this register's own chain has a
    /// document before the held one: the answer is behind, nothing learnt.
    NoChecks,
    /// The tax service has no check of this register, and the held document is the register's
    /// FIRST (`tax_answer::Before::Nothing`): for it "nothing" is the predecessor — not taken, or
    /// the tax service lags.
    NoChecksBeforeFirst,
    /// The question got no check: no answer, an answer that says nothing, or a refusal of the
    /// question itself with a definite code (an answer about the register: the link is up).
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

/// What a person reads, in the command's language and in the maintenance page's.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SaidToAPerson {
    pub en: &'static str,
    pub uk: &'static str,
}

/// What a person is told when the tax service's latest check is this register's own code request
/// whose answer was lost (`None` — the hold is kept for anything else): the held document was signed
/// on what stood before that request, so no send of it can be taken — the way out is the ruling. ONE
/// sentence for the check of the held document (the command and the page) and for «Передати ще раз».
pub fn own_request_stands_before(reason: &KeepReason) -> Option<SaidToAPerson> {
    match reason {
        KeepReason::AnotherOfOurs {
            reading:
                Reading::OwnRequest {
                    state: RequestState::Outstanding,
                },
            ..
        } => Some(SaidToAPerson {
            en: "the tax service's latest check is this register's own request for offline codes \
                 (its answer was lost), and the held document was signed without it: as it is, it \
                 will not be taken — rule it \"not accepted\" and make the receipt again",
            uk: "Останній у ДПС — запит офлайн-кодів цієї каси, відповідь на який загубилась, а \
                 утриманий документ підписано без нього: у такому вигляді ДПС його не прийме. \
                 Ухваліть рішення «не прийнято» і пробийте чек ще раз.",
        }),
        _ => None,
    }
}

/// What the answer says about a held document, for this resolver and «Передати ще раз»
/// ([`read_and_record`]). One thing is narrower than [`tax_answer::read`]: a check that cannot be
/// opened is no answer here whatever its number names — nothing is accepted, sent again or left to
/// a person on a number alone (bd `PRRO_GATE-e69`, the interrupted drain).
pub(super) async fn read_about_the_held(
    pool: &SqlitePool,
    fiscal_number: &str,
    asked_by: &'static str,
    subject: &Subject,
    asked: &Asked,
) -> sqlx::Result<Reading> {
    let about = About::nobody_waits(fiscal_number, asked_by);
    let reading = read_and_record(pool, &about, subject, asked).await?.reading;
    Ok(match &asked.raw {
        Raw::Check {
            content: Content::Unopenable,
            ..
        } => Reading::SaysNothing(Why::Unopenable),
        _ => reading,
    })
}

/// What a reading of the answer does to a held document — this resolver's and «Передати ще раз»'s
/// (module docs). Pure; WHAT the answer is to the document has been read already
/// ([`tax_answer::read`]).
pub fn decide(reading: Reading, asked: &Asked) -> Decision {
    let actual_id = match &asked.raw {
        Raw::Check { id, .. } => id.clone(),
        _ => String::new(),
    };
    Decision::Keep(match reading {
        Reading::This if actual_id.trim().is_empty() => KeepReason::NoFiscalId,
        Reading::This => {
            return Decision::Accept {
                server_fiscal_no: actual_id,
            }
        }
        Reading::Predecessor => KeepReason::Predecessor { actual_id },
        // The tax service holds no document of this register: exactly what it holds BEFORE the
        // register's first document. For any other document its answer is behind.
        Reading::Empty {
            nothing_before: true,
        } => KeepReason::NoChecksBeforeFirst,
        Reading::Empty {
            nothing_before: false,
        } => KeepReason::NoChecks,
        Reading::OwnBehind { .. }
        | Reading::OwnRequest {
            state: RequestState::Superseded,
        } => KeepReason::AnswerBehind { actual_id, reading },
        Reading::SaysNothing(Why::Unopenable) => KeepReason::Unreadable { actual_id },
        Reading::NoAnswer | Reading::SaysNothing(_) | Reading::Refused { .. } => {
            KeepReason::Indeterminate {
                reason: asked.reason(),
            }
        }
        Reading::OwnLater { .. }
        | Reading::OwnRequest { .. }
        | Reading::OwnRuledOut { .. }
        | Reading::OwnUndecided { .. }
        | Reading::OwnNeverOwed { .. } => KeepReason::AnotherOfOurs { actual_id, reading },
        Reading::Foreign => KeepReason::Foreign { actual_id },
    })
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
    /// Refused: by whom, and what it left.
    Refused { refusal: HeldRefusal },
}

/// What was refused ([`HeldOutcome::Refused`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HeldRefusal {
    /// The completion refused (a concurrent resolution won the authority CAS) — nothing changed.
    Completion { error: String },
    /// The tax service refused the receipt because it stands behind this register's own code
    /// request: it is `REJECTED`, never registered, and the register is out of the stop
    /// ([`refuse_behind_own_request`]).
    BehindOwnRequest,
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
    /// ([`Reading::is_no_answer`] — an answer that cannot be read is treated as no answer), or is
    /// behind what the ledger proves ([`Reading::is_behind`]), or the tax service says it does not
    /// know the register ([`Reading::is_not_registered`]), or said so before and nothing may be sent
    /// ([`nothing_may_be_sent_for`]). Reported only —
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
    let Some((evidence, asked)) =
        held_evidence_probe::run_tick_for_fn_observed(pool, view, fiscal_number).await?
    else {
        return Ok(None);
    };
    // What the answer says about the held document, read under the register's lease.
    let hold = read_hold(pool, fiscal_number, &evidence).await?;
    let reading = match &hold {
        Ok(Hold {
            subject: Some(subject),
            ..
        }) => {
            Some(read_about_the_held(pool, fiscal_number, "held_resolver", subject, &asked).await?)
        }
        _ => None,
    };
    // bd `PRRO_GATE-e69` step 3: `lastChk` could not be asked, its answer says nothing, or it is
    // behind — reported, nothing else (the supervisor decides about the mode). It answered and the
    // drain is interrupted over this hold — the classic stop first, in its own short transaction,
    // then the logic below exactly as it is: a register the tax service does not heal stays
    // stopped, as before.
    let last_chk_not_asked = match reading {
        Some(reading) => {
            reading.is_no_answer()
                || reading.is_behind()
                || reading.is_not_registered()
                || nothing_may_be_sent_for(pool, fiscal_number, reading).await?
        }
        // Nothing to read the answer against: only whether it is one.
        None => matches!(
            asked.raw,
            Raw::NoAnswer
                | Raw::SaysNothing(_)
                | Raw::Check {
                    content: Content::Unopenable,
                    ..
                }
        ),
    };
    if !last_chk_not_asked {
        crate::services::offline_sync::drain_interrupt::restore_stop(
            pool,
            fiscal_number,
            HELD_RESOLVER_ACTOR,
        )
        .await?;
    }
    let outcome =
        resolve_observed(pool, view, fiscal_number, &evidence, hold, reading, &asked).await?;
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

/// Does `reading` lead to the resend arm alone while the tax service's "not registered" stands over
/// the register (bd `PRRO_GATE-6ax5`)? Nothing is sent for it then
/// (`delivery_reservation::authorize_resend`), so the pass can do nothing: the document waits, and
/// the register sells offline over it meanwhile.
async fn nothing_may_be_sent_for(
    pool: &SqlitePool,
    fiscal_number: &str,
    reading: Reading,
) -> sqlx::Result<bool> {
    Ok(matches!(
        reading,
        Reading::Predecessor
            | Reading::Empty {
                nothing_before: true
            }
    ) && registration_check::suspicion_stands(pool, fiscal_number).await?)
}

/// The hold the answer is about, with what the verdict needs.
struct Hold {
    reservation_id: ReservationId,
    document_id: DocumentId,
    doc_type: String,
    online: bool,
    /// Its content hash; `None` — it has none, and there is nothing to read an answer against.
    unsigned_xml_sha256: Option<[u8; 32]>,
    subject: Option<Subject>,
}

/// Re-read the hold after the question: the same predicate the probe used, shared with the resend
/// permit (`authorize_resend`). `Err` — why it is not the hold the question was asked about.
async fn read_hold(
    pool: &SqlitePool,
    fiscal_number: &str,
    evidence: &HeldEvidence,
) -> anyhow::Result<Result<Hold, &'static str>> {
    #[allow(clippy::type_complexity)]
    let row: Option<(Vec<u8>, Vec<u8>, String, bool, Option<Vec<u8>>)> = sqlx::query_as(&format!(
        "SELECT dr.reservation_id, fd.document_id, fd.doc_type, \
                fd.offline_fiscal_no IS NULL, fd.unsigned_xml_sha256 \
         {HELD_TRANSIENT_HOLD_FROM_WHERE} AND dr.fiscal_number = ? LIMIT 1"
    ))
    .bind(fiscal_number)
    .fetch_optional(pool)
    .await?;
    let Some((reservation, document, doc_type, online, unsigned)) = row else {
        return Ok(Err("the hold no longer rests"));
    };
    if hex_lower(&reservation) != evidence.reservation_id_hex {
        return Ok(Err("the hold changed under the probe"));
    }
    let to_arr = |what: &str, bytes: &[u8]| {
        <[u8; 16]>::try_from(bytes).map_err(|_| anyhow::anyhow!("{what} != 16 bytes"))
    };
    let unsigned_xml_sha256 = unsigned.and_then(|v| <[u8; 32]>::try_from(v.as_slice()).ok());
    let document_id = DocumentId::from_bytes(to_arr("document_id", &document)?);
    let subject = match unsigned_xml_sha256 {
        Some(_) => Some(Subject::of_document(pool, document_id).await?),
        None => None,
    };
    Ok(Ok(Hold {
        reservation_id: to_arr("reservation_id", &reservation)?,
        document_id,
        doc_type,
        online,
        unsigned_xml_sha256,
        subject,
    }))
}

/// `reading` — what `asked` says about `hold`'s document (`None`: it has nothing to be read
/// against).
async fn resolve_observed(
    pool: &SqlitePool,
    view: &RuntimeView<'_>,
    fiscal_number: &str,
    evidence: &HeldEvidence,
    hold: Result<Hold, &'static str>,
    reading: Option<Reading>,
    asked: &Asked,
) -> anyhow::Result<HeldOutcome> {
    let Hold {
        reservation_id,
        document_id,
        doc_type,
        online,
        unsigned_xml_sha256,
        subject,
    } = match hold {
        Ok(hold) => hold,
        Err(why) => return Ok(HeldOutcome::NotEligible { why }),
    };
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
    // Which verdicts over it are a person's (`marks_a_person`).
    let of_the_delivery = drain_hold || held_end;
    let nc03 = {
        let mut conn = pool.acquire().await?;
        is_restored_hold(&mut conn, fiscal_number, reservation_id).await?
    };
    if nc03 {
        return Ok(HeldOutcome::NotEligible {
            why: "node_state was rebuilt at boot around this hold (NC-03) — operator-only",
        });
    }
    let (Some(h), Some(subject), Some(reading)) = (unsigned_xml_sha256, subject, reading) else {
        return Ok(HeldOutcome::NotEligible {
            why: "the held document has no content hash",
        });
    };

    let (server_fiscal_no, proof) = match decide(reading, asked) {
        Decision::Accept { server_fiscal_no } => (server_fiscal_no, PROOF_LAST_CHK),
        // E1a: the tax service shows its latest check is our predecessor — or, for the register's
        // first document, that it holds none: it does not hold the held document. Only this earns
        // a resend.
        Decision::Keep(KeepReason::Predecessor { .. } | KeepReason::NoChecksBeforeFirst) => {
            match resend_arm(
                pool,
                view.dps,
                view.fn_sign,
                fiscal_number,
                reservation_id,
                &subject,
                &ResendAuthority::held_resolver(),
                moves_the_shift(online, &doc_type),
            )
            .await?
            {
                Ok(accepted) => accepted,
                Err(reason) => return kept(pool, reservation_id, of_the_delivery, reason).await,
            }
        }
        // Our own code request stands where the held receipt was to go: the receipt is sent once
        // more, and a refusal that says exactly that is its definite refusal (module docs).
        Decision::Keep(
            reason @ KeepReason::AnotherOfOurs {
                reading:
                    Reading::OwnRequest {
                        state: RequestState::Outstanding,
                    },
                ..
            },
        ) => {
            let behind = match online && SOLD_OVER_DOC_TYPES.contains(&doc_type.as_str()) {
                true => signed_before_the_request(pool, fiscal_number, document_id).await?,
                false => None,
            };
            let Some(request) = behind else {
                return kept(pool, reservation_id, of_the_delivery, reason).await;
            };
            let refused = match resends_said(pool, reservation_id, &request).await? {
                ResendsSaid::BehindTheRequest => true,
                // Answered some other way already: a person's, and never a second automatic send.
                ResendsSaid::SomethingElse => {
                    return kept(pool, reservation_id, of_the_delivery, reason).await
                }
                ResendsSaid::Nothing => false,
            };
            let sent = match refused {
                true => None,
                false => match resend_arm(
                    pool,
                    view.dps,
                    view.fn_sign,
                    fiscal_number,
                    reservation_id,
                    &subject,
                    &ResendAuthority::held_resolver(),
                    false,
                )
                .await?
                {
                    Ok(accepted) => Some(accepted),
                    Err(KeepReason::ResendRefused { code, detail })
                        if refused_behind(&request, code, &detail) =>
                    {
                        None
                    }
                    Err(reason) => {
                        return kept(pool, reservation_id, of_the_delivery, reason).await
                    }
                },
            };
            match sent {
                Some(accepted) => accepted,
                None => {
                    let taken_out = refuse_behind_own_request(
                        pool,
                        fiscal_number,
                        reservation_id,
                        document_id,
                        evidence.lnd,
                        request,
                        asked.shown_id(),
                    )
                    .await;
                    let refusal = match taken_out {
                        Ok(()) => HeldRefusal::BehindOwnRequest,
                        Err(e) => {
                            let error = format!("{e:#}");
                            tracing::warn!(
                                target: "prro::services::reconciliation::held_resolution",
                                fiscal_number,
                                %error,
                                "the refused receipt could not be taken out — nothing changed"
                            );
                            HeldRefusal::Completion { error }
                        }
                    };
                    return Ok(HeldOutcome::Refused { refusal });
                }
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
            refusal: HeldRefusal::Completion {
                error: e.to_string(),
            },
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

/// The audit `event_type` (WARNING, entity `delivery_reservation`) of a receipt taken out as refused
/// because it stood behind this register's own code request ([`refuse_behind_own_request`]).
pub const HELD_REFUSED_BEHIND_OWN_REQUEST_EVENT: &str = "HELD_REFUSED_BEHIND_OWN_REQUEST";

/// The outstanding lost code request the held receipt `document_id` was signed WITHOUT (bd
/// `PRRO_GATE-7xpb`), or `None` — then the hold is a person's, as any other check of ours. All of:
///   * the request is the register's outstanding one. The tax service's latest check is that very
///     request (`RequestState::Outstanding`), so it WAS processed;
///   * it was built on exactly what the receipt was: its `built_on` is the receipt's
///     `previous_hash`. A register with nothing before the two (both `NULL`) is left to a person:
///     what a refusal names then was never observed;
///   * it left before the receipt was made — its first row (the intent, or the lost answer) is older
///     than the receipt's `doc_prepared`;
///   * no Z that still stands counted the receipt ([`NAMED_BY_A_STANDING_Z_SQL`]). Such a Z is
///     signed with the receipt's money in it; refused here and rung again in the next shift, that
///     money would be reported twice, and nobody would be told. That is a person's to weigh.
///
/// Reads only.
async fn signed_before_the_request(
    pool: &SqlitePool,
    fiscal_number: &str,
    document_id: DocumentId,
) -> sqlx::Result<Option<Ambiguity>> {
    let mut conn = pool.acquire().await?;
    let request =
        offline_code_replenish::outstanding_ambiguity_on(&mut conn, fiscal_number).await?;
    let Some((request, built_on)) = request.and_then(|r| r.built_on.map(|b| (r, b))) else {
        return Ok(None);
    };
    let behind: bool = sqlx::query_scalar(&format!(
        "SELECT previous_hash IS ? AND NOT {NAMED_BY_A_STANDING_Z_SQL} AND EXISTS ( \
             SELECT 1 FROM audit_log r JOIN audit_log d ON r.audit_id < d.audit_id \
              WHERE r.entity_type = 'node_state' \
                AND r.entity_id = fiscal_documents.fiscal_number \
                AND r.event_type IN (?, ?) \
                AND json_extract(r.event_payload_json, '$.request_sha256') = ? \
                AND d.entity_type = 'fiscal_document' AND d.entity_id = ? \
                AND d.event_type = 'doc_prepared') \
         FROM fiscal_documents WHERE document_id = ?"
    ))
    .bind(&built_on[..])
    .bind(offline_code_replenish::EVENT_CODES_REQUEST_INTENT)
    .bind(offline_code_replenish::EVENT_CODES_REQUEST_AMBIGUOUS)
    .bind(hex_lower(&request.request_sha256))
    .bind(format!("{document_id:?}"))
    .bind(&document_id.as_bytes()[..])
    .fetch_one(&mut *conn)
    .await?;
    Ok(behind.then_some(request))
}

/// Does an answer to a resend say that the receipt stands behind `request`: `-12`, the tax service's
/// tip (`store`) is the request, and what it read in the receipt (`chk`) is what the request was
/// built on? BOTH hashes, each read by its own tag: with either one missing or another the refusal
/// says something else, and nothing is concluded from it.
fn refused_behind(request: &Ambiguity, code: Option<i32>, text: &str) -> bool {
    code == Some(-12)
        && mac_recovery::regex_extract_store_hash(text) == Some(request.request_sha256)
        && mac_recovery::regex_extract_chk_hash(text)
            .is_some_and(|chk| request.built_on == Some(chk))
}

/// What the resends of a held receipt have been answered so far ([`resends_said`]).
enum ResendsSaid {
    /// None was sent, or none was answered: an attempt without an answer is not a verdict.
    Nothing,
    /// One was refused exactly as [`refused_behind`] says.
    BehindTheRequest,
    /// One got any other answer.
    SomethingElse,
}

/// The answers on record of this reservation's resends (`HELD_RESEND_RESULT`, whoever sent): a
/// process that died between the answer and the transaction that acts on it is settled by the record
/// and sends nothing again. Reads only.
async fn resends_said(
    pool: &SqlitePool,
    reservation_id: ReservationId,
    request: &Ambiguity,
) -> sqlx::Result<ResendsSaid> {
    #[allow(clippy::type_complexity)]
    let answers: Vec<(Option<String>, Option<i32>, Option<String>)> = sqlx::query_as(
        "SELECT json_extract(event_payload_json, '$.verdict'), \
                json_extract(event_payload_json, '$.code'), \
                json_extract(event_payload_json, '$.text') \
         FROM audit_log \
         WHERE entity_type = 'delivery_reservation' AND entity_id = ? AND event_type = ?",
    )
    .bind(hex_lower(&reservation_id))
    .bind(HELD_RESEND_RESULT_EVENT)
    .fetch_all(pool)
    .await?;
    if answers
        .iter()
        .any(|(_, code, text)| refused_behind(request, *code, text.as_deref().unwrap_or_default()))
    {
        return Ok(ResendsSaid::BehindTheRequest);
    }
    let answered = |verdict: &Option<String>| verdict.as_deref() != Some("Unanswered");
    Ok(
        match answers.iter().any(|(verdict, ..)| answered(verdict)) {
            true => ResendsSaid::SomethingElse,
            false => ResendsSaid::Nothing,
        },
    )
}

/// The receipt the tax service refused because it stands behind this register's own code request, in
/// ONE `BEGIN IMMEDIATE` (any failure rolls all of it back, and the next pass starts from the record):
///   * the receipt `SENDING → REJECTED`, the hold closed, the register out of the stop
///     (`delivery_reservation::refuse_held_tx`) — what a definite refusal of a first send before the
///     number leaves, and the seed untouched by it;
///   * the lost request confirmed (`offline_code_replenish::confirm_late_tx`, the chain's mover 4) —
///     unless offline documents stand over the receipt: then the drain re-chains them onto the
///     request and settles it with them (`rechain`);
///   * the receipt's request `REJECTED`, by the same step as after a first send's refusal: a repeat of
///     its key is told "not issued", and the cash program rings the receipt again under a new one;
///   * one [`HELD_REFUSED_BEHIND_OWN_REQUEST_EVENT`] row.
async fn refuse_behind_own_request(
    pool: &SqlitePool,
    fiscal_number: &str,
    reservation_id: ReservationId,
    document_id: DocumentId,
    lnd: i64,
    request: Ambiguity,
    last_chk_id: Option<&str>,
) -> anyhow::Result<()> {
    let fiscal_number = fiscal_number.to_string();
    let cleared = offline_code_replenish::cleared_row(
        &fiscal_number,
        &request,
        "processed",
        last_chk_id,
        offline_code_replenish::TRIGGER_HELD_DOCUMENT,
        RequestedBy::Service,
    );
    with_immediate(pool, move |tx| {
        Box::pin(async move {
            let refused = refuse_held_tx(tx, reservation_id).await?;
            let settled = refused.undelivered_tail.is_empty();
            if settled
                && !offline_code_replenish::confirm_late_tx(tx, &fiscal_number, &request, cleared)
                    .await?
            {
                anyhow::bail!("the chain seed is not what the lost code request was built on");
            }
            let request_id: Vec<u8> =
                sqlx::query_scalar("SELECT request_id FROM fiscal_documents WHERE document_id = ?")
                    .bind(&document_id.as_bytes()[..])
                    .fetch_one(&mut **tx)
                    .await?;
            let request_id = <[u8; 16]>::try_from(request_id.as_slice())
                .map_err(|_| anyhow::anyhow!("request_id != 16 bytes"))?;
            // `false`: the inbox reaper has closed the row already.
            ingress_inbox::mark_rejected_if_processing_tx(tx, &request_id).await?;
            let entity = hex_lower(&reservation_id);
            let payload = serde_json::json!({
                "fiscal_number": fiscal_number,
                "reservation_id": entity,
                "document_id": hex_lower(document_id.as_bytes()),
                "lnd": lnd,
                "request_id": hex_lower(&request_id),
                "request_sha256": hex_lower(&request.request_sha256),
                "previous_hash": request.built_on.as_ref().map(|h| hex_lower(h)),
                "request_settled": settled,
                "undelivered_behind_it": refused.undelivered_tail.len(),
                "mode_target": refused.mode_target.as_str(),
            })
            .to_string();
            audit_log::append_tx(
                tx,
                "delivery_reservation",
                &entity,
                HELD_REFUSED_BEHIND_OWN_REQUEST_EVENT,
                Severity::Warning,
                Some(HELD_RESOLVER_ACTOR),
                Some(&payload),
            )
            .await?;
            Ok::<(), anyhow::Error>(())
        })
    })
    .await
}

/// The audit `event_type` (WARNING, entity `delivery_reservation`, once per reservation) of a pass
/// over a hold of the delivery (a drain hold, the session's held END) or of an online document that
/// ended in a verdict for a
/// person: the tax service's latest check is neither the held document nor its predecessor — a
/// foreign tip, or another document or code request of ours (the row's `reason` names it) (bd
/// `PRRO_GATE-e69` step 3, review round R1). An answer that cannot be read, and one that is behind
/// ("no document" of a register with history among them), is no verdict and marks
/// nothing; a mark written before that rule stays. Over an ONLINE document (bd `PRRO_GATE-hdgz`) the
/// resolver's attempts being spent is one too ([`marks_a_person`]): the tax service shows what stood
/// before it after every attempt, and the resolver sends nothing more. A definite refusal of a resend is already recorded
/// by the resend's own `HELD_RESEND_RESULT` row (verdict `Refused`) and gets no second row. Read
/// by [`hold_needs_a_person`].
pub const HELD_NEEDS_A_PERSON_EVENT: &str = "HELD_NEEDS_A_PERSON";

/// The reasons a pass keeps a hold for a PERSON (review round R1): what the tax service SAID — a
/// foreign tip, another check of ours than the ledger explains — and the same shown by the `lastChk`
/// asked after a resend refused as a copy. Not "the attempts are spent" (nothing was refused), not
/// a lagging, behind or missing answer, not one that cannot be read: the mark ends the
/// interrupts of this hold for good, and nothing was learnt.
fn needs_a_person(reason: &KeepReason) -> bool {
    match reason {
        KeepReason::Foreign { .. } | KeepReason::AnotherOfOurs { .. } => true,
        KeepReason::DuplicateNotShown { after } => needs_a_person(after),
        _ => false,
    }
}

/// Is `reason` marked for a person? [`needs_a_person`], and over an online document (not
/// `of_the_delivery`) also "the attempts are spent": the resolver will not send it again, and the
/// register must not go on selling offline over it. Over a hold of the delivery that stays no
/// verdict (review round R1).
fn marks_a_person(of_the_delivery: bool, reason: &KeepReason) -> bool {
    needs_a_person(reason)
        || (!of_the_delivery && matches!(reason, KeepReason::ResendAttemptsSpent { .. }))
}

/// The hold stays for `reason`; a reason for a person ([`marks_a_person`]) is marked, once per
/// reservation ([`HELD_NEEDS_A_PERSON_EVENT`]), in one short transaction — the mark after which the
/// register no longer sells offline over the hold (`offline_sync::drain_interrupt`; under an END it
/// never does).
async fn kept(
    pool: &SqlitePool,
    reservation_id: ReservationId,
    of_the_delivery: bool,
    reason: KeepReason,
) -> anyhow::Result<HeldOutcome> {
    if marks_a_person(of_the_delivery, &reason) {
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

/// `HELD_AUTO_RESOLVED.proof` / `DELIVERY_RETRY_ACCEPTED.proof`: `lastChk` showed our document.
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

/// E1a — the resend arm, entered only on `Keep(Predecessor)` or `Keep(NoChecksBeforeFirst)`: this
/// resolver's and the operator's «Передати ще раз»'s, by their `authority`; and this resolver's
/// over a receipt behind our own code request ([`signed_before_the_request`]).
/// `Ok(Ok((id, proof)))`: accept with that id; `Ok(Err(reason))`: the hold stays.
/// `moves_the_shift`: [`moves_the_shift`] of the document.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn resend_arm(
    pool: &SqlitePool,
    dps: &dyn DpsChannel,
    fn_sign: &CheckSignBlob,
    fiscal_number: &str,
    reservation_id: ReservationId,
    subject: &Subject,
    authority: &ResendAuthority,
    moves_the_shift: bool,
) -> anyhow::Result<Result<(String, &'static str), KeepReason>> {
    // The scope gates (document type and online origin — or a drain hold, slice E2 — and NC-03)
    // live in the permit itself (`delivery_reservation::authorize_resend` under the
    // authority), so every resend under one authority meets them.
    let verdict = stage_send::resend_held(pool, dps, reservation_id, authority).await?;
    // The tax service may hold the document although it refused the resend: ask once more. Only
    // `lastChk` showing our document, with its id, resolves.
    let ask_again = || async {
        let again = tax_answer::ask_whole(dps, fn_sign).await;
        read_about_the_held(pool, fiscal_number, "after_a_resend", subject, &again)
            .await
            .map(|reading| decide(reading, &again))
    };
    Ok(match verdict {
        ResendVerdict::Accepted { server_fiscal_no } => Ok((server_fiscal_no, PROOF_RESEND_ANSWER)),
        // The refusal names our document as the tax service's tip, but carries no id.
        ResendVerdict::AlreadyHeld => match ask_again().await? {
            Decision::Accept { server_fiscal_no } => {
                Ok((server_fiscal_no, PROOF_RESEND_DUPLICATE_REFUSAL))
            }
            Decision::Keep(after) => Err(KeepReason::DuplicateNotShown {
                after: Box::new(after),
            }),
        },
        ResendVerdict::Unanswered { detail } => Err(KeepReason::ResendUnanswered { detail }),
        // The shift may already stand where this document moves it — because the tax service took
        // the first send. The refusal itself proves neither that nor the contrary; when our
        // document is not shown it is a definite refusal like any other.
        ResendVerdict::Refused { code, detail }
            if moves_the_shift && code.is_some_and(|c| SHIFT_STATE_REFUSALS.contains(&c)) =>
        {
            match ask_again().await? {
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
