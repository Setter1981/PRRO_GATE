//! Deterministic reference model (spec §6).
//!
//! In-memory predictor of the expected ledger for an `Op` sequence — pure data
//! and pure logic, no SQLite / `inline::run` / `ScriptedDps`.  Each non-fault
//! valid op mutates this deterministically; the Task 4 differential later
//! asserts `real == model`.
//!
//! Seed lanes (spec §6):
//!   - online-origin doc advances the seed at **ACK** (finalize);
//!   - offline-origin doc advances the seed at **OFFLINE_LOCAL_ACK** (issuance)
//!     and remains *issued* through every later drain state.
//!
//! The "issued" predicate uses a model-local FORK of the issued-set,
//! `MODEL_OFFLINE_ISSUED_STATES`, guarded by an equality test against the prod
//! SSOT const `fiscal_documents::OFFLINE_ISSUED_STATES` (U1 D3, anti-shared-
//! const): a prod-side boundary change turns the differential RED, not silent-inherit.

use std::collections::{BTreeMap, BTreeSet};

use sqlx::SqlitePool;

use crate::op::{
    DpsScript, L5Kind, Op, OperatorResolutionKind, PaidShape, PeerTruth, ReplenishLeaf,
    ReturnShape, RoundedReceipt, WireResponse, WrongRounding, DPS_RECOVERY_TIP,
};
use prro::db::models::enums::{DocState, DocType, NodeMode, OfflineSessionState, ShiftState};

/// What the rows of the resting hold say of it (re-read with it, `sync_held_reservation`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct HoldMarks {
    /// The send got no answer that can be used: the outcome is not known. (A `-12`, an unnamed
    /// status or a definite refusal in the drain is an answer: a person's — but `-13`, which says
    /// nothing of the document.)
    pub outcome_unknown: bool,
    /// A start rebuilt the register's state around the hold.
    pub rebuilt_by_a_start: bool,
    /// A pass over the hold read an answer it leaves to a person, or its resend was refused.
    pub left_to_a_person: bool,
    /// What rests is the END of the session being delivered — whatever the shifts are.
    pub is_the_sessions_end: bool,
}

/// The END of the session a register (`?1`) is delivering that will never be that session's END,
/// when it is the last one — refused before it had a number (bd `PRRO_GATE-ljsc`) or ruled "not
/// accepted" by a person (bd `PRRO_GATE-pp16`): its local number. Another one is made over it. The
/// harness's own words, not production's.
pub const REFUSED_END: &str = "SELECT d.lnd FROM fiscal_documents d \
     WHERE d.fiscal_number = ?1 AND d.doc_type = 'OFFLINE_SESSION_END' \
       AND (d.state = 'REJECTED' OR (d.state = 'REQUIRES_MANUAL_RECONCILIATION' \
                                     AND d.chain_superseded_at IS NOT NULL)) \
       AND NOT EXISTS (SELECT 1 FROM fiscal_documents l \
                       WHERE l.fiscal_number = ?1 AND l.lnd > d.lnd \
                         AND l.doc_type IN ('OFFLINE_SESSION_BEGIN', 'OFFLINE_SESSION_END')) \
       AND EXISTS (SELECT 1 FROM offline_sessions s \
                   WHERE s.fiscal_number = ?1 AND s.state = 'DRAINING')";

/// U1 D3 — model-local FORK of the offline-origin "issued" set.  Deliberately a
/// SEPARATE literal from the prod SSOT const
/// `fiscal_documents::OFFLINE_ISSUED_STATES`; equality is enforced by
/// `teeth_d3_forked_set_matches_prod_const`, so a prod-side boundary change turns
/// the differential RED (a conscious model update) instead of silently
/// propagating into the oracle (anti-shared-const).
pub const MODEL_OFFLINE_ISSUED_STATES: [&str; 8] = [
    "OFFLINE_LOCAL_ACK",
    // CS-3 S7-1: a HELD send outcome (ambiguous / transient / -12 / drain-reject) rests the
    // offline-origin doc at SENDING under a PENDING_APPLY reservation — a legitimate issued
    // (non-lost) state, mirroring prod `fiscal_documents::OFFLINE_ISSUED_STATES`.
    "SENDING",
    "SENT",
    "KVT1",
    "ERROR_RETRYABLE",
    "KVT2",
    "REJECTED",
    "REQUIRES_MANUAL_RECONCILIATION",
];

/// A predicted fiscal mutation for one op (the differential, Task 4, checks
/// these against the real seam).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Mutation {
    /// The local document number the op allocated / advanced.
    pub lnd: i64,
    /// The document state the op left the doc in.
    pub doc_state: DocState,
    /// The MAC seed (tip) AFTER the op (None ⟺ still genesis).
    pub seed_after: Option<[u8; 32]>,
    /// The tip the new doc chains onto (its `previous_hash`) — the seed BEFORE
    /// the op.
    pub previous_hash: Option<[u8; 32]>,
    /// The offline code ordinal consumed (1-based), or None for online ops.
    pub code_consumed: Option<i64>,
    /// Expected shift state after this op when the op intentionally drives the
    /// shift machine.  Receipt-only ops leave this as None.
    pub shift_state_after: Option<ShiftState>,
}

/// The predicted outcome of applying one op.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ExpectedOutcome {
    /// A deterministic fiscal mutation (differential-checked in Task 4).
    Mutated(Mutation),
    /// A TRUE no-op: a typed refusal / idempotent replay that leaves the ledger
    /// entirely unchanged — NO row, NO lnd, NO seed, NO code (spec §5 invalid /
    /// re-entry ops, or a valid op refused BEFORE any row is written).
    NoMutation,
    /// B2 — a refusal that is NOT issuance but DOES mint a legal NON-ISSUED row:
    /// an online DPS-reject (Sending→Rejected, `inline::run` Err) and an
    /// offline-ack refusal that aborted a signed doc (no code / no session →
    /// Aborted).  The lnd IS consumed (the row exists) but NO receipt issued —
    /// the seed does NOT advance and no code is consumed.  Distinct from
    /// `NoMutation` so the harness asserts the RIGHT thing per class (≤1 new
    /// non-issued row here vs zero rows for `NoMutation`).
    NoIssuanceRow,
    /// A fault / not-yet-deterministically-modelled op (crash, reboot, and —
    /// for Task 1 — drain / go_online): the fault oracle (Task 5) owns these
    /// (re-sync from the real DB).  Task 4 enriches drain / go_online into
    /// `Mutated`.  The pure model does NOT mutate here.
    Fault,
    /// CS-3 operator-completion (1b): the predicted outcome of an `OperatorComplete` op.
    /// `Some(ReleasedWitness)` ⟺ the model predicts a LEGAL release (the held doc transitions, the
    /// fence clears, the node un-halts — the model has ALSO mutated `self` accordingly); `None` ⟺ the
    /// model predicts a REFUSED completion (no held reservation rests, or an origin cross-check
    /// contradiction) → the hold is left intact and `self` is unchanged.  The release oracle
    /// (`run_harness`) asserts the anti-BRICK witness + the doc/seed/mode transition, NOT the per-doc
    /// differential (a release is not a fresh issuance).
    Release(Option<ReleasedWitness>),
    /// bd `PRRO_GATE-hpc` — a T=112 replenish.  Its own class because it is the ONLY op that mutates
    /// durable state WITHOUT minting a document: on `granted` the code pool grows and the chain seed
    /// moves to a NON-DOCUMENT value (`sha256(request_xml)`, witnessed by migration 040), while
    /// `next_lnd` does NOT move.  Every other mutating op ties a seed advance to an issuance, so
    /// reusing `Mutated` / `NoMutation` here would either demand a doc that does not exist or assert
    /// a seed that legitimately moved did not.  A dedicated variant keeps the carve-out narrow and
    /// compiler-enforced instead of a blanket exemption.
    Replenish { granted: bool },
}

/// The model's mirror of an outstanding ambiguous code request (`RefModel::pending_t112`) — what
/// production's settling of it reads, in the model's own symbols.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PendingT112 {
    /// The seed the request was built on (production's `built_on_seed`).
    pub built_on: Option<[u8; 32]>,
    /// The request's symbol — the peer's tip once it processed it.
    pub request: [u8; 32],
    /// The newest accepted document then (production's `accepted_lnd`).
    pub accepted_lnd: Option<i64>,
    /// Is the peer's LATEST CHECK (what `lastChk` answers) still the request? It stops being so
    /// when the peer takes anything else; a `-12` that only DECLARES a tip does not change it.
    pub peer_latest_is_request: bool,
}

/// The cashier every fixture shift is opened by (the interpreter's own constant).
pub const FIXTURE_CASHIER: &str = "test-cashier";

/// A detached shift as the model holds it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DetachedShift {
    /// Its closing document.
    pub closing_lnd: i64,
    /// `ClosingLocalPendingDrain`, or `RequiresManualReconciliation` after a drain's stop.
    pub state: ShiftState,
    /// The cashier who opened it: busy on this register, for every OTHER register, until it is
    /// delivered.
    pub opener: String,
}

/// Deterministic in-memory ledger predictor for one `fiscal_number`.
#[derive(Debug, Clone)]
pub struct RefModel {
    /// MAC tip (the unsigned-xml hash of the highest issued doc); None = genesis.
    pub seed: Option<[u8; 32]>,
    /// Next local document number to allocate.
    pub next_lnd: i64,
    pub shift_state: ShiftState,
    pub mode: NodeMode,
    /// The active offline session state, if any (offline lane is fixture-seeded).
    pub session: Option<OfflineSessionState>,
    /// Offline codes issued to / consumed by this session.
    pub codes_issued: i64,
    pub codes_consumed: i64,
    /// bd `PRRO_GATE-h7b` — does the PEER recognise the tip our next request would embed?
    ///
    /// The model tracks the PREDICATE, not the peer's whole history, and that is a deliberate
    /// ceiling: it can no more enumerate what DPS has ever accepted than it can compute a document
    /// hash. What it CAN derive is whether the value our seed currently holds is one the peer took
    /// — every mover that advances our seed already knows whether the peer moved with it.
    ///
    /// Genesis is always "seen" — an empty `<MAC>` is what a fresh FN legitimately sends — so it is
    /// represented by absence rather than by a member of this set.
    ///
    /// Populated through ONE door (`peer_accepts`), so a future mover cannot advance the peer and
    /// forget to record what it now recognises.
    pub peer_seen: BTreeSet<[u8; 32]>,
    /// Peer-tip axis PHASE D — how many AMBIGUOUS T=112 replenishes have moved the peer alone.
    ///
    /// A counter of its own, not `codes_issued`, and the reason is a trap worth stating: the harness
    /// re-syncs `codes_issued` from reality after every replenish (prod dedups by value, so reality
    /// owns the count). An ambiguous replenish grants no code, so that re-sync would REWIND any
    /// increment made here — and the next ambiguous one would then mint the SAME symbol, which reads
    /// as "the peer did not move". Silent, and exactly wrong.
    pub ambiguous_t112_count: i64,
    /// Per-lnd document state.
    pub docs: BTreeMap<i64, DocState>,
    /// Peer-tip axis PHASE C (spec §8.1) — the chain link each document was MINTED onto, keyed by
    /// lnd, in the model's symbolic algebra.
    ///
    /// Prod writes `fiscal_documents.previous_hash` once, at mint, and never rewrites it; the
    /// `NotAcceptedOffline` rewind reads exactly that column back (`delivery_reservation.rs`
    /// `offline_cohort_cleanup`).  The model used to mark that rewind with `seed = None` — a "this
    /// value is not mine to know" flag, checked relationally by `run_harness` against the ledger.
    /// That sufficed while the only question asked of the tip was *did it move*.  It stops
    /// sufficing the moment the tip is COMPARED — against the peer's, to derive a `-12` — because
    /// the marker compares equal to genesis, and a model that thinks it is at genesis when the
    /// ledger is three documents along will manufacture divergences that production never had.
    ///
    /// So the model mirrors prod's DERIVATION rather than its result: record the link at mint,
    /// restore that same link at the rewind.
    pub doc_prev: BTreeMap<i64, Option<[u8; 32]>>,
    /// LNDs of shift-lifecycle docs (`SHIFT_OPEN` / `SHIFT_CLOSE` /
    /// `Z_REPORT`).  Z quiescence blocks on in-flight receipts, not on earlier
    /// lifecycle artifacts that can legally rest at `SENT` while the shift has
    /// already advanced at the SEND boundary.
    pub shift_lifecycle_lnds: BTreeSet<i64>,
    /// bd PRRO_GATE-wcq — which of the lifecycle lnds are `SHIFT_OPEN` documents (the rest are
    /// `SHIFT_CLOSE` / `Z_REPORT`). The orphaned-pending-drain-shift rule needs the anchor's
    /// kind: an OLPD shift is anchored by its SHIFT_OPEN, a CLPD shift by its closing document.
    pub shift_open_lnds: BTreeSet<i64>,
    /// A.3 PR-C — lnds of OFFLINE-origin docs (`offline_fiscal_no` was
    /// assigned).  Distinguishes an offline-ER (issued, NOT a D5-gate blocker)
    /// from an online-ER (non-issued, a blocker) — the `docs` map stores only
    /// `DocState`, which loses the origin the D5 predicate needs.
    pub offline_origin_lnds: BTreeSet<i64>,
    /// lnds of the offline sessions' BEGIN / END documents: no receipts, so no Z waits for one
    /// (the END of a delivered session may rest `SENT` on an `ONLINE` register). Recorded by the
    /// slice-3 half after every step, each row checked by the identity oracle
    /// (`S3Model::note_boundaries`).
    pub boundary_lnds: BTreeSet<i64>,
    /// lnds that reached the tax service — a server fiscal number was stamped (observed at
    /// `SENT` / `KVT1` / `KVT2` / `ACK`, `S3Model::observe`; the number stays when a document
    /// moves on).
    pub numbered_lnds: BTreeSet<i64>,
    /// B10 — whether this offline session has already minted its DocType=9
    /// OFFLINE_SESSION_BEGIN.  The model predicts the BEGIN INDEPENDENTLY (from
    /// first principles, NOT by mirroring the impl) as the FIRST offline doc of a
    /// session; this flag makes that once-only (mirrors the impl's request_id
    /// idempotency gate).
    pub session_has_begin: bool,
    /// B10 — whether this session has already minted its DocType=10
    /// OFFLINE_SESSION_END (at drain finalize).  Once-only, like the BEGIN.
    pub session_has_end: bool,
    /// bd `PRRO_GATE-ljsc` — the session's last END was refused before it had a number, or a person
    /// ruled it "not accepted": the next one is a new document, the drain's an hour later. No hour
    /// passes for it inside a story, so until the settle a drain makes none.
    pub end_refused: bool,

    // ── L0 cash-on-hand (INV-21) — DERIVED, never accumulated ─────────────
    //
    // bd PRRO_GATE-6hl.  **Production maintains nothing.** `aggregate_shift_cash`
    // RE-DERIVES the drawer from the ledger on every read, so a document's cash
    // contribution appears and disappears purely as a function of its CURRENT
    // state (`fiscal_documents::counted_in_turnover`).  The model used to keep an
    // incremental SCALAR instead, mutated at the ~9 issuance sites and reversed at
    // the bd x5o cancel sites.  The two agreed only while the counted set was the
    // TERMINAL {ACK, OFFLINE_LOCAL_ACK}: nothing could enter it except at
    // issuance, so "add once at issuance" was EQUIVALENT to deriving.  bd
    // PRRO_GATE-a6n moved entry EARLIER (the issuance boundary), which makes
    // transitions INTO the counted set reachable AFTER the fact — and an
    // incremental accumulator has no hook on those.  The operator-completion
    // release is exactly such a hook: it moves the held doc `Sending → Sent`
    // (Accepted) or `→ RMR` and touched cash in NEITHER direction, leaking a whole
    // cash leg (`[OfflineSell, OperatorComplete(Accepted), OnlineEpz]` — the model
    // refused guard-3c over an empty drawer while prod, counting the doc at SENT,
    // admitted and minted).
    //
    // So the model DERIVES too:
    //   cash_on_hand() = opening_cash_kop
    //                  + Σ { cash_by_lnd[l] | counted_in_turnover(docs[l], origin(l)) }
    // Reversal stops being a thing that can be FORGOTTEN, because it falls out of
    // the document's state.  Every future state edge into or out of the counted set
    // is covered by construction — not by a fourth patch of the same shape.
    //
    // **Model formula (§1.2 restricted, L0 scope):**
    //   SELL / service-in           →  +CASH_AMOUNT_KOP
    //   RETURN / service-out / EPZ  →  −CASH_AMOUNT_KOP
    //   INV-21 refusal: a RETURN is refused fail-closed (NoMutation) when
    //                   `cash_on_hand() < CASH_AMOUNT_KOP`.
    //
    // **Cash identification:** type_code "0" (D1 frozen invariant).
    // Fuzzer fixture (interp.rs:64-65) always uses type_code:"0", sum_kop:15000
    // → 100% cash. Model hard-codes CASH_AMOUNT_KOP (see below) instead of
    // per-op amounts (the op alphabet does not expose payment details).
    /// The CURRENT shift's opening anchor — the model's mirror of the open shift's
    /// `shifts.cash_balance_kop`, which prod's `cash_on_hand_for_fn` adds to the shift
    /// aggregate.  Re-anchored at every shift-open from `carry_cash_kop`, and on a fault
    /// re-sync (`adopt_cash`) to whatever part of reality's drawer the model's own
    /// per-document legs do not explain.
    pub opening_cash_kop: i64,
    /// bd PRRO_GATE-x5o / PRRO_GATE-6hl — the cash leg each CURRENT-shift document carries,
    /// keyed by lnd, recorded AT MINT **regardless of the state the document landed in**.
    /// That mirrors prod exactly: the payment is stored in `payload_json` when the row is
    /// written, and `counted_in_turnover` decides PER READ whether it counts — so a doc that
    /// enters or leaves the counted set later needs no bookkeeping hook at all.  A document
    /// with no cash leg (a DocType=9 offline BEGIN, a SHIFT_OPEN / Z_REPORT) has no entry.
    /// CLEARED at every shift-open: prod's aggregates are scoped to the open `shift_id`, so a
    /// prior shift's legs must not follow the drawer across the boundary — and RE-SCOPED from the
    /// real ledger on a fault re-sync, the one window in which reality can cross that boundary
    /// without the model predicting it.
    pub cash_by_lnd: BTreeMap<i64, i64>,
    /// Paid receipts (audit row 20) — the Z payment-form rows each CURRENT-shift SELL / RETURN
    /// contributes, keyed by lnd: `(type_code, name, in, out)`, what each leg SETTLED (handed over
    /// less the change given from it).  Kept exactly like `cash_by_lnd` (recorded at mint whatever
    /// the landing state, counted by `counted_in_turnover` on every read, cleared at a shift open,
    /// re-scoped on a fault re-sync), so a Z's forms are derived from the same facts as the
    /// drawer.
    pub forms_by_lnd: BTreeMap<i64, Vec<ZForm>>,
    /// Paid receipts — the model's own prediction of every Z it minted, by the Z's lnd: the
    /// payment forms (`type_code`, `name`, in, out) aggregated over the shift's receipts counted
    /// at that moment.  The harness compares each with the Z the op really minted.
    pub z_forms_predicted: BTreeMap<i64, Vec<ZForm>>,
    /// Cash rounding — what each CURRENT-shift receipt was rounded by, `(is it a return, the
    /// signed kopecks)`, keyed by lnd; kept, counted, cleared and re-scoped exactly like
    /// `forms_by_lnd` (a receipt that is not rounded has no entry).
    pub rounding_by_lnd: BTreeMap<i64, (bool, i64)>,
    /// Cash rounding — the four rounding totals of every Z the model minted, by the Z's lnd
    /// ([`Self::predicted_z_rounding`]), next to `z_forms_predicted`.
    pub z_rounding_predicted: BTreeMap<i64, [i64; 4]>,

    // ── Cross-shift cash carry (mirrors prod `shifts.cash_balance_kop`) ────
    // Prod carry semantics (operator decision 2026-07-10, `cash_ledger.rs:13-18`):
    // a NEW shift's `opening_cash = prior shift's cash_balance_kop` (the last
    // CLOSED shift's persisted CLOSING drawer), or 0 for the FN's first shift.
    // A real SHIFT_CLOSE (Z_REPORT) OVERWRITES `cash_balance_kop` with the
    // closing drawer; a force-close (`SellWithClosedShift`) NEVER persists, so
    // the row keeps its OPENING value. This field is the model's mirror of that
    // persisted anchor: it is written to `cash_on_hand` ONLY at a REAL close
    // (online Z happy path, the operator's Accepted ruling on a held Z, the
    // offline drain finalize, and a close inside a fault window —
    // `adopt_fault_deferred`), applied as the opening
    // at the NEXT shift-open, and left UNTOUCHED by a force-close (so the next
    // open carries the force-closed shift's opening, exactly like prod).
    pub carry_cash_kop: i64,
    /// The register's cash mode (migration 052, operator decision 2026-12-14): `true` — CARRY, a
    /// new shift opens on `carry_cash_kop`; `false` — RESET, it opens on 0 (prod's default, like
    /// WebCheck: no `cash_carry_settings` row).  Fixed for a whole case: the harness sets the
    /// register's row before the first op ([`Self::with_cash_carry`] + `FuzzCtx::set_cash_carry`),
    /// and no op changes it.  `carry_cash_kop` keeps mirroring the persisted closing drawer in
    /// both modes — prod stores it on every close; only its use as the opening differs.
    pub carries_cash: bool,

    /// CS-3 operator-completion (1b) — the FN's CS-3 `PENDING_APPLY` RESERVATION-hold as
    /// `(held_lnd, online_origin, held_doc_type)`, if any (the fence enforces ≤1).  The document
    /// TYPE joined the tuple under bd `PRRO_GATE-k3y`: prod applies a §3.4 shift-state edge when the
    /// held document is shift-family, so the model cannot predict `shift_state` without it. It rides
    /// the SAME tuple rather than a companion field deliberately — a second field would carry an
    /// "always set together" convention, and this one is compiler-enforced instead.
    /// This is a reality-tracked
    /// PRECONDITION (the "is a completable hold resting, and of which origin" state), RE-SYNCED by the
    /// harness from the real `delivery_reservation` table after every op via
    /// `sync_held_reservation` — NOT independently predicted per-op.  It is NARROWER than "a Sending
    /// doc under STOP_MODE": a drain/crash transport failure commits SENDING + halts WITHOUT a CS-3
    /// reservation and is NOT operator-completable.  The release OUTCOME (`released_witness` axes)
    /// stays INDEPENDENTLY predicted + checked — only this precondition is state-synced (the pattern
    /// of `adopt_fault_deferred`, which syncs `docs`/`mode`/`session` from reality).
    /// The last member: the held document is the END of the session being delivered, held after a
    /// lost answer (`interp::held_session_end`) — a "not accepted" ruling on it is refused.
    pub held_reservation: Option<(i64, bool, DocType, bool)>,

    /// Peer-tip axis PHASE C (spec §4, §8) — the model's OWN mirror of the DPS peer's chain tip.
    ///
    /// Phase A gave the HARNESS a peer (`PeerLedger`: real bytes, fed by the stub's replies); phase
    /// C gives the MODEL one, in its own symbolic algebra, moved by the same §4 movers table. Two
    /// INDEPENDENT derivations of one quantity, which is the only arrangement in which either is
    /// falsifiable — `run_harness` projects both onto {Genesis, Doc(lnd), NonDoc} and demands they
    /// agree. Phase A's own first run is the argument for doing it this way: the assertion found a
    /// missing mover (T=112 rides a queue the send-side observer cannot see) before any override
    /// existed to be confused by it.
    pub peer_tip: Option<[u8; 32]>,

    /// Peer-tip axis PHASE C — set the moment the model can no longer KNOW the peer's tip.
    ///
    /// A held / ambiguous wire outcome after `CALL_STARTED`, or a crash parked inside the wire
    /// call: whether the peer took the document is exactly the thing nobody can determine. The
    /// generator-chosen `Took`/`NotTook` leaf that RESOLVES these is phase C-2 (spec §5); until it
    /// lands the model states its ignorance and the harness stops comparing, rather than guessing.
    /// Same discipline as phase A's `mark_diverged`, same reason: a guess here would silently
    /// redefine the contract under test. Cleared only by a fault re-sync, which hands the peer over
    /// from the harness (spec §8.3 — the peer is ENVIRONMENT state with no ledger row to re-derive
    /// it from).
    pub peer_unknown: bool,

    /// 2026-12-21 — an `AmbiguousUnasked` code request whose answer was lost and whose question
    /// got no answer either: production's OUTSTANDING ambiguity
    /// (`offline_code_replenish::outstanding_ambiguity`), which the next replenish — or, since
    /// 2026-12-22, the next ONLINE document — settles first.
    pub pending_t112: Option<PendingT112>,

    /// 2026-12-22 — the request's symbol the LAST op settled before its online document
    /// (production's `CLEARED` row with the trigger `before_document`); `None`: it settled
    /// nothing. The harness holds the real rows to it.
    pub settled_before_document: Option<[u8; 32]>,

    /// Does `node_state.current_shift_id` name a shift? A reality-synced PRECONDITION
    /// (`fence_active`'s pattern): the Z's dispatch refuses a register without one before the
    /// write path's staged lane, so before the step that settles a lost code-request answer.
    pub current_shift_known: bool,

    /// Does a suspicion stand over the register — the tax service said it does not know it
    /// (`registration::Books`)? Told by the registration lanes before a step; the gateway may ask
    /// then, and sends nothing.
    pub suspected: bool,

    /// CS-3 S7-2 — is the FN's **active-reservation fence** raised?  This is a STRICTLY WIDER
    /// predicate than `held_reservation.is_some()` and the two must not be conflated:
    /// `held_reservation` is only the `OUTCOME_OBSERVED` + `PENDING_APPLY` window (an
    /// operator-completable hold), while the fence also covers the IN-FLIGHT states
    /// `RESERVED_NOT_STARTED` / `CALL_STARTED` — an unresolved delivery with no completable hold.
    ///
    /// Found by the fuzzer at `FUZZ_CASES=4096`, shrunk to `[Crash(Send), Replenish(Granted)]`: a
    /// crash at the Send stage leaves `CALL_STARTED` residue, prod's T=112 refuses (correctly — the
    /// chain seed must not move while a delivery outcome is unknown), and a model gated on
    /// `held_reservation` predicted `granted`.  Adjudicated PROD = CORRECT.
    ///
    /// Like `held_reservation` this is a reality-synced PRECONDITION, not an independent prediction
    /// (`sync_fence_active`, after every op).  The honest consequence: the harness verifies *given the
    /// fence state, the fenced op behaves correctly* — it does NOT independently verify that the fence
    /// rises in the right circumstances.  That is the job of `tests/fn_fence_active.rs`.
    pub fence_active: bool,

    /// The marks of the hold in [`Self::held_reservation`] (all `false` with none).
    pub hold_marks: HoldMarks,

    /// Item 5b — the fixture cashier (one for every register of the multi-register lane) has a
    /// shift active on ANOTHER register.  Set by the multi-register driver before each op from
    /// the OTHER models' predicted `shift_state` (production's predicate: a register whose
    /// shift state is not CREATED / CLOSED / ERROR); `false` for a single register.  An offline
    /// SHIFT_OPEN is then refused before anything is minted.
    pub cashier_busy_elsewhere: bool,

    /// bd `PRRO_GATE-frt` — the shift state the drain's STOP moved the shift from: what prod's
    /// Critical `OFFLINE_DRAIN_HALTED_ESCALATE_MANUAL` row records as `current_shift_state`, the
    /// evidence "resume delivery" cross-checks its derivation against (its D7). `None` when the
    /// shift is not in manual reconciliation by a drain stop (another escalation, or none).
    pub drain_stop_from: Option<ShiftState>,

    /// lnds a "not accepted" ruling (`NotAccepted` online, `NotAcceptedOffline` offline) took
    /// out — prod's `chain_superseded_at` on the held document itself (never cleared).
    pub ruled_out_lnds: BTreeSet<i64>,

    /// The first lnd of the register's latest offline session (its BEGIN): an offline-origin
    /// document from it on is a document of that session (prod's `offline_session_id`). `None` —
    /// the session has no document yet.
    pub session_from_lnd: Option<i64>,

    /// PRRO_GATE-91b — the register's time axis: the clock, the stamps the offline / shift
    /// limits are computed from, the emergency regime and the crossings it recorded
    /// (`time_model`). The write path's time gate is predicted from it (`judge_time`).
    pub time: crate::time_model::TimeModel,

    /// The register's DETACHED shifts, oldest first: closed offline, not yet delivered, and left
    /// behind by a shift opened beside them. Every field above that speaks of "the shift" is the
    /// CURRENT one's; a detached shift moves only with the drain ([`Self::drain_backlog`]), the
    /// return after a ruling ([`Self::resume_delivery_after_ruling`]) and the interpreter's
    /// force-close. Held to the ledger after every step (`outage_days::check_detached`).
    pub detached: Vec<DetachedShift>,

    /// Who the next request names (`FuzzCtx::name_in_requests`; `None` — nobody), and the cashier
    /// who opened the current shift. Whose the request's document then is: [`Self::cashier_of`].
    pub named: Option<String>,
    pub opener: String,

    /// W6 slice 2 — the fiscal number this model predicts for.  Every reality-adopting /
    /// reality-syncing read (`adopt_fault_deferred`, `adopt_precondition`, `sync_held_reservation`,
    /// `sync_fence_active`) scopes its SQL to THIS fn: with two FNs on one database an unscoped
    /// read would adopt the OTHER tenant's ledger/mode/fence as this one's.  Defaults to the
    /// primary fixture FN (mirrors `interp.rs` `FN`); siblings override via [`Self::for_fn`].
    fn_id: String,
}

/// L0 — the cash amount used by every SELL/RETURN in the fuzzer fixture.
/// Mirrors `SELL_PAYLOAD` / interp.rs:64: `"sum_kop":15000`, `"type_code":"0"`.
/// INDEPENDENT constant — NOT derived from the prod impl (anti-shared-const,
/// mirrors U1 D3 discipline for the cash oracle).
pub const CASH_AMOUNT_KOP: i64 = 15_000;

/// Paid receipts — one Z payment-form row: `(type_code, name, sum_in_kop, sum_out_kop)`.
pub type ZForm = (String, String, i64, i64);

/// Paid receipts — what one SELL / RETURN does to the money, as the model derives it: the drawer
/// delta (cash legs net of change; `+` in, `−` out) and the Z payment-form rows it contributes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReceiptMoney {
    pub cash: i64,
    pub forms: Vec<ZForm>,
    /// The cash rounding, signed (`0` — none): `cash` and `forms` count it already.
    pub rounding: i64,
}

impl ReceiptMoney {
    /// The fixture receipt (`interp.rs` `SELL_PAYLOAD`: one leg `"Cash"`, `type_code "0"`,
    /// `CASH_AMOUNT_KOP`) — every core SELL / RETURN op and every crash-completed sell.
    pub fn fixture(is_return: bool) -> Self {
        let form = if is_return {
            ("0".to_string(), "Cash".to_string(), 0, CASH_AMOUNT_KOP)
        } else {
            ("0".to_string(), "Cash".to_string(), CASH_AMOUNT_KOP, 0)
        };
        Self {
            cash: if is_return {
                -CASH_AMOUNT_KOP
            } else {
                CASH_AMOUNT_KOP
            },
            forms: vec![form],
            rounding: 0,
        }
    }

    /// The cash a RETURN pays out of the drawer (what the drawer floor is checked against);
    /// `0` for a SELL.
    fn cash_out(&self) -> i64 {
        (-self.cash).max(0)
    }
}

/// Paid receipts — the goods of every paid receipt: one line of 12 000 kop.  The model's OWN
/// copy (anti-shared-const: the interpreter builds the request from its own table).
const PAID_GOODS_KOP: i64 = 12_000;
/// The names the fixture's payment slots carry (`interp.rs` `ensure_payment_methods`: slot 1
/// cash "Готівка", slot 2 card "Картка") — what the Z groups a form by besides its class.
const CASH_FORM_NAME: &str = "Готівка";
const CARD_FORM_NAME: &str = "Картка";

/// One payment leg of a paid receipt, as the model sees it.
#[derive(Debug, Clone, Copy)]
enum Leg {
    Cash(i64),
    Card(i64),
}

/// The L5 `Valid` probe's receipt (one cash leg of 15 000 in the "Готівка" slot).
fn l5_valid_money() -> ReceiptMoney {
    ReceiptMoney {
        cash: CASH_AMOUNT_KOP,
        forms: vec![(
            "0".to_string(),
            CASH_FORM_NAME.to_string(),
            CASH_AMOUNT_KOP,
            0,
        )],
        rounding: 0,
    }
}

/// Paid receipts — the model's derivation of a paid receipt, from first principles (the rules of
/// the reference program and the operator's decisions, not production's code): the declared total
/// must be the goods; a SELL paid above the goods gives the excess as change from ONE cash leg,
/// the largest (the earliest on a tie), and only up to that leg; a RETURN pays back exactly the
/// goods.  `Err(code)`: refused before anything is minted, `code` naming the refusal.
fn paid_money(declared: i64, legs: &[Leg], is_return: bool) -> Result<ReceiptMoney, &'static str> {
    if declared != PAID_GOODS_KOP {
        return Err("DeclaredTotalMismatch");
    }
    let amount = |l: &Leg| match l {
        Leg::Cash(a) | Leg::Card(a) => *a,
    };
    let paid: i64 = legs.iter().map(amount).sum();
    let mut change = vec![0_i64; legs.len()];
    if is_return {
        if paid != PAID_GOODS_KOP {
            return Err("ReturnPaymentsMismatch");
        }
    } else if paid < PAID_GOODS_KOP {
        return Err("UnderpaymentRefused");
    } else if paid > PAID_GOODS_KOP {
        let excess = paid - PAID_GOODS_KOP;
        let mut from: Option<usize> = None;
        for (i, l) in legs.iter().enumerate() {
            if let Leg::Cash(a) = l {
                if from.is_none_or(|j| *a > amount(&legs[j])) {
                    from = Some(i);
                }
            }
        }
        match from {
            Some(i) if excess <= amount(&legs[i]) => change[i] = excess,
            _ => return Err("ChangeExceedsCash"),
        }
    }
    let mut cash = 0;
    let mut forms = Vec::new();
    for (l, rm) in legs.iter().zip(change) {
        let settled = amount(l) - rm;
        let (code, name) = match l {
            Leg::Cash(_) => {
                cash += settled;
                ("0", CASH_FORM_NAME)
            }
            Leg::Card(_) => ("1", CARD_FORM_NAME),
        };
        if settled != 0 {
            let (inn, out) = if is_return {
                (0, settled)
            } else {
                (settled, 0)
            };
            forms.push((code.to_string(), name.to_string(), inn, out));
        }
    }
    Ok(ReceiptMoney {
        cash: if is_return { -cash } else { cash },
        forms,
        rounding: 0,
    })
}

/// Paid receipts — the model's prediction for an [`Op::PaidSell`]: the money, or the refusal.
pub fn paid_sell_money(shape: PaidShape) -> Result<ReceiptMoney, &'static str> {
    let g = PAID_GOODS_KOP;
    let (declared, legs): (i64, Vec<Leg>) = match shape {
        PaidShape::ExactCash => (g, vec![Leg::Cash(12_000)]),
        PaidShape::OverpaidCash => (g, vec![Leg::Cash(20_000)]),
        PaidShape::CardOnly => (g, vec![Leg::Card(12_000)]),
        PaidShape::CardAndCashWithChange => (g, vec![Leg::Card(5_000), Leg::Cash(10_000)]),
        PaidShape::TwoCashLegs => (g, vec![Leg::Cash(5_000), Leg::Cash(9_000)]),
        PaidShape::ChangeExceedsCash => (g, vec![Leg::Card(15_000), Leg::Cash(2_000)]),
        PaidShape::DeclaredTotalMismatch => (12_500, vec![Leg::Cash(12_000)]),
    };
    paid_money(declared, &legs, false)
}

/// Paid receipts — the model's prediction for an [`Op::PaidReturn`] (every shape converts; the
/// drawer floor is the caller's).
pub fn paid_return_money(shape: ReturnShape) -> Result<ReceiptMoney, &'static str> {
    let legs = match shape {
        ReturnShape::Cash => vec![Leg::Cash(12_000)],
        ReturnShape::Card => vec![Leg::Card(12_000)],
        ReturnShape::CardAndCash => vec![Leg::Card(5_000), Leg::Cash(7_000)],
    };
    paid_money(PAID_GOODS_KOP, &legs, true)
}

/// Cash rounding — what the client's rounding makes of a receipt, from the rule itself: the sum
/// to pay is the goods total plus the rounding, and the money, the change and the drawer are all
/// counted from THAT sum; the goods total stays what it is. `Err(code)`: the ingress refuses it
/// under this error code, before anything is minted; `cash_on_hand` is the drawer it would read.
///
/// The order of the refusals is the gateway's (`convert.rs`): the command, the size, a cash leg, a
/// sale's card above its goods; a sum to pay above zero and whole tens, both asked of what the
/// largest cash leg is left to pay; then the payments; then — a return — the drawer.
pub fn rounded_money(r: &RoundedReceipt, cash_on_hand: i64) -> Result<ReceiptMoney, &'static str> {
    let owed = r.goods_kop + r.rounding_kop;
    // What is handed over: (cash, card).
    let (cash, card) = match r.wrong {
        Some(WrongRounding::WithoutCash) => (0, owed),
        Some(WrongRounding::TotalNotPositive | WrongRounding::CardAboveGoods) => (10, r.card_kop),
        _ => (owed + r.over_kop - r.card_kop, r.card_kop),
    };
    // The largest cash leg carries the rounding; what it is left to pay before it is the goods less
    // every other leg.
    let largest = r.split_kop.max(cash - r.split_kop);
    let base = r.goods_kop - card - (cash - largest);
    if r.rounding_kop != 0 {
        if r.wrong == Some(WrongRounding::NotSupported) {
            return Err("CASH_ROUNDING_NOT_SUPPORTED");
        }
        if r.rounding_kop.abs() > 50 {
            return Err("CASH_ROUNDING_TOO_LARGE");
        }
        if cash == 0 {
            return Err("CASH_ROUNDING_WITHOUT_CASH");
        }
        // A card above the whole sale: change no cash can give, as without a rounding.
        if !r.is_return && card > r.goods_kop.max(owed) {
            return Err("CHANGE_EXCEEDS_CASH");
        }
        if base <= 0 || base + r.rounding_kop <= 0 {
            return Err("CASH_ROUNDING_TOTAL_NOT_POSITIVE");
        }
        if (base + r.rounding_kop) % 10 != 0 {
            return Err("CASH_ROUNDING_NOT_TEN_KOPECKS");
        }
    }
    assert_eq!(
        r.wrong, None,
        "a wrong request of this family is refused: {r:?}"
    );
    if r.is_return && cash + card != owed {
        return Err("RETURN_PAYMENTS_MISMATCH");
    }
    // What the receipt settles in cash, net of change.
    let settled = owed - card;
    if r.is_return && cash_on_hand < settled {
        return Err("CASH_INSUFFICIENT");
    }
    // Change is given from the largest cash leg, and only up to it.
    if cash - settled > largest {
        return Err("CHANGE_EXCEEDS_CASH");
    }
    let form = |class: &str, name: &str, kop: i64| {
        let (inn, out) = if r.is_return { (0, kop) } else { (kop, 0) };
        (class.to_string(), name.to_string(), inn, out)
    };
    let mut forms = vec![form("0", CASH_FORM_NAME, settled)];
    if card != 0 {
        forms.push(form("1", CARD_FORM_NAME, card));
    }
    Ok(ReceiptMoney {
        cash: if r.is_return { -settled } else { settled },
        forms,
        rounding: r.rounding_kop,
    })
}

/// Paid receipts — the refusal the model predicts for a paid op BEFORE anything is minted (the
/// conversion's), given the drawer `cash_on_hand` it would read: `Some(code)` names it.  `None`
/// for any other op, and for a paid op the conversion admits (what follows is the write path's).
/// An [`Op::Rounded`]'s is the error code the handler answers ([`rounded_money`]).
pub fn paid_refusal(op: &Op, cash_on_hand: i64) -> Option<&'static str> {
    match op {
        Op::Rounded(r, _) => rounded_money(r, cash_on_hand).err(),
        Op::PaidSell(shape) => paid_sell_money(*shape).err(),
        Op::PaidReturn(shape) => match paid_return_money(*shape) {
            Err(code) => Some(code),
            Ok(m) if m.cash_out() > 0 && cash_on_hand < m.cash_out() => Some("CashInsufficient"),
            Ok(_) => None,
        },
        _ => None,
    }
}

/// The primary fixture fiscal number — mirrors `interp.rs` `FN` ("4000000001").  Deliberately a
/// SEPARATE constant (anti-shared-const, same discipline as [`CASH_AMOUNT_KOP`]): the harness
/// asserts the pair agrees (`run_harness` entry), so drift fails loudly instead of silently
/// scoping the model's adoption reads to a fiscal number the interpreter never writes.
const DEFAULT_FN: &str = "4000000001";

impl RefModel {
    /// W6 slice 2 — rebind this model to a sibling fiscal number (builder-style, for the
    /// multi-FN fixtures).  The fixture SHAPE (shift/session/codes) stays whatever the
    /// constructor set; only the scoping identity changes.
    pub fn for_fn(mut self, fn_id: &str) -> Self {
        self.fn_id = fn_id.to_string();
        self
    }

    /// The fiscal number this model predicts for.
    pub fn fn_id(&self) -> &str {
        &self.fn_id
    }

    /// Migration 052 — a register whose cash mode is CARRY (builder-style; the twin of
    /// `FuzzCtx::set_cash_carry`).  Without it the model predicts prod's default, RESET.
    pub fn with_cash_carry(mut self) -> Self {
        self.carries_cash = true;
        self
    }

    /// The one closing document of the current shift, issued offline in the register's OPEN session
    /// and not delivered yet — what a shift opened beside it needs (the write path's Step 5′,
    /// `closing_issued_in_open_session_tx`, every clause: the current shift, its session OPEN,
    /// exactly one; the document waiting for the drain, taken and not confirmed yet, or `SENDING`
    /// as the hold the register may sell offline beside).
    ///
    /// Of that hold the model knows everything but one clause, "no verdict for a person over it":
    /// no lane of this model interrupts a drain, so no hold rests here under an `OPEN` session of an
    /// `OFFLINE` register; the link lane (`invariant_fuzzer_link`) and `shift_detached_three_days`
    /// drive that.
    fn undelivered_close_in_open_session(&self) -> Option<i64> {
        let session_open = self.session == Some(OfflineSessionState::Open);
        let opened_at = self.shift_open_lnds.iter().next_back().copied();
        let mut closing = self
            .shift_lifecycle_lnds
            .iter()
            .copied()
            .filter(|lnd| !self.shift_open_lnds.contains(lnd))
            .filter(|lnd| opened_at.is_none_or(|open| *lnd > open))
            .filter(|lnd| {
                matches!(
                    self.docs.get(lnd),
                    Some(
                        DocState::OfflineLocalAck
                            | DocState::Sending
                            | DocState::Sent
                            | DocState::Kvt1
                            | DocState::Kvt2
                    )
                )
            })
            .filter(|lnd| session_open && self.of_the_session(*lnd));
        let (Some(only), None) = (closing.next(), closing.next()) else {
            return None;
        };
        let held_offline = matches!(self.held_reservation, Some((lnd, false, _, _)) if lnd == only);
        (self.docs.get(&only) != Some(&DocState::Sending) || held_offline).then_some(only)
    }

    /// PRRO_GATE-91b — the case's emergency regime (the twin of `FuzzCtx::set_lifted`).
    pub fn with_lifted(mut self, lifted: crate::time_model::Lifted) -> Self {
        self.time.lifted = lifted;
        self
    }

    /// PRRO_GATE-91b — the time gate for a request of document `doc`: `Some(code)` when the time
    /// limits refuse it.
    ///
    /// - only the documents a passed limit stops reach the gate
    ///   (`time_model::refused_past_a_limit`, the model's own table);
    /// - what refuses before the gate ([`Self::refusal_before_the_limits`], bd `PRRO_GATE-s3yt`)
    ///   has its own code: no limit is judged, no crossing of a lifted one recorded;
    /// - what refuses only behind the gate ([`Self::refusal_after_the_limits`]) changes neither:
    ///   the limit is told, a lifted one's crossing recorded;
    /// - an ONLINE register is judged by the 24 h limit only (Law 265/95 art. 5: the 36 h and
    ///   168 h limits are on offline work);
    /// - the shift, then the session, then the month (`time_model::verdict`); a lifted limit
    ///   never refuses;
    /// - admitted past a LIFTED limit, the crossing is recorded once (per session / per Kyiv
    ///   month) — with the budgets the gate judged, so an ONLINE register records none.
    ///
    /// The refusal is kept in `time.refusal` for the harness, which holds production's answer to
    /// it.
    pub fn judge_time(&mut self, doc: DocType) -> Option<&'static str> {
        if self.refusal_before_the_limits(doc).is_some() {
            None
        } else {
            self.judge_limits(doc)
        }
    }

    /// The register's current shift refuses a document of `doc`: the model's own table, by the
    /// shift's state and the channel (`offline`), whatever the shift's age and its receipts.
    pub fn shift_refusal(doc: DocType, shift: ShiftState, offline: bool) -> Option<&'static str> {
        use DocType as D;
        use ShiftState as S;
        match (doc, shift) {
            // A state nobody leaves without a person: before the kind of the document.
            (_, S::Error) => Some("SHIFT_IN_ERROR"),
            (_, S::RequiresManualReconciliation) => Some("SHIFT_MANUAL_RECON"),
            (D::ShiftOpen, S::Closed) => None,
            (D::ShiftOpen, S::ClosingLocalPendingDrain) => {
                (!offline).then_some("SHIFT_CLOSING_IN_FLIGHT")
            }
            (D::ShiftOpen, _) => Some("SHIFT_ALREADY_OPEN"),
            (_, S::Opened) => None,
            (_, S::OpenedLocalPendingDrain) => (!offline).then_some("SHIFT_OPEN_PENDING_DRAIN"),
            (D::ZReport | D::ShiftClose, S::ClosingLocalPendingDrain) => {
                Some("SHIFT_CLOSING_IN_FLIGHT")
            }
            (_, S::ClosingLocalPendingDrain) => Some("POST_LOCAL_CLOSE_SALE_REFUSED"),
            (_, S::Created | S::Opening | S::Closing | S::Closed) => Some("NO_OPEN_SHIFT"),
        }
    }

    /// Is a document of `doc` signed by the shift's opener and nobody else? The model's own table
    /// (operator's decision 2026-12-13; the tax service: one signatory within a shift). The close
    /// may be a senior cashier's, the opening makes its cashier the opener, the session's BEGIN and
    /// END name nobody.
    fn is_the_openers_alone(doc: DocType) -> bool {
        use DocType as D;
        matches!(
            doc,
            D::Sell | D::Return | D::ServiceIn | D::ServiceOut | D::CashAdvanceEpz
        )
    }

    /// Who opened the shift a document would be bound to; `None` — no shift is open.
    fn open_shift_opener(&self) -> Option<&str> {
        let open = matches!(
            self.shift_state,
            ShiftState::Opened | ShiftState::OpenedLocalPendingDrain
        );
        (open && self.current_shift_known).then_some(self.opener.as_str())
    }

    /// Whose the request for `doc` is (operator's decision 2026-12-29): whom it names, whoever that
    /// is; naming nobody, an opening is the register's primary cashier's and the opener's documents
    /// are the opener's. `None` — nobody's: no shift is open, or a close that names nobody.
    pub fn cashier_of(&self, doc: DocType) -> Option<&str> {
        match self.named.as_deref() {
            Some(named) => Some(named),
            None if doc == DocType::ShiftOpen => Some(FIXTURE_CASHIER),
            None if Self::is_the_openers_alone(doc) => self.open_shift_opener(),
            None => None,
        }
    }

    /// The opener's document asked for by another cashier: refused before anything is made of it,
    /// online and offline alike. With no shift open there is no opener to be another than.
    pub fn signer_refusal(&self, doc: DocType) -> Option<&'static str> {
        let opener = self.open_shift_opener()?;
        (Self::is_the_openers_alone(doc) && self.cashier_of(doc) != Some(opener))
            .then_some("SIGNER_CASHIER_MISMATCH")
    }

    /// A shift opened just now is the cashier's whose request it was.
    fn opened_by_the_asking_cashier(&mut self) {
        if let Some(cashier) = self.cashier_of(DocType::ShiftOpen) {
            self.opener = cashier.to_string();
        }
    }

    /// The node refuses every document: by its mode, or — online — because the tax service said the
    /// register is not registered and the word is not settled yet. Offline that word forbids no
    /// document: nothing is sent there.
    pub fn node_refusal(&self) -> Option<&'static str> {
        match self.mode {
            NodeMode::Online => self.suspected.then_some("NODE_BLOCKED"),
            NodeMode::GoingOffline | NodeMode::Offline => None,
            NodeMode::GoingOnline => Some("NODE_GOING_ONLINE"),
            NodeMode::Blocked => Some("NODE_BLOCKED"),
            NodeMode::StopMode if self.the_stop_waits_for_the_tax_service() => {
                Some("NODE_WAITS_TAX_SERVICE")
            }
            NodeMode::StopMode => Some("NODE_STOP_MODE"),
            NodeMode::CryptoDegraded => Some("NODE_CRYPTO_DEGRADED"),
            NodeMode::Deregistered => Some("REGISTER_DEREGISTERED"),
        }
    }

    /// Is a stopped register's only want the tax service's answer (the same key later, no person)?
    /// A hold rests whose outcome is simply not known, on a document the gateway settles by itself:
    /// an online receipt, shift open or Z, or a document (or the END) of the offline session being
    /// delivered; no shift of the register, a detached one included, is in manual reconciliation
    /// (the END also beside a shift whose own document of that session a ruling cancelled); no
    /// start rebuilt the register around the hold, and no pass has left it to a person.
    ///
    /// What rests and its marks are ADOPTED ([`HoldMarks`], [`Self::held_reservation`]); that these
    /// and no others make the difference is the model's.
    fn the_stop_waits_for_the_tax_service(&self) -> bool {
        use DocType as D;
        let to_a_person = self.shift_state == ShiftState::RequiresManualReconciliation
            || self
                .detached
                .iter()
                .any(|shift| shift.state == ShiftState::RequiresManualReconciliation);
        let marks = self.hold_marks;
        let settled_by_the_gateway =
            self.held_reservation
                .is_some_and(|(lnd, online, doc, end_beside_the_shift)| {
                    let own = if online {
                        matches!(
                            doc,
                            D::Sell
                                | D::Return
                                | D::ServiceIn
                                | D::ServiceOut
                                | D::CashAdvanceEpz
                                | D::ShiftOpen
                                | D::ZReport
                        )
                    } else {
                        self.of_the_session(lnd)
                            && matches!(
                                self.session,
                                Some(OfflineSessionState::Open | OfflineSessionState::Draining)
                            )
                    };
                    end_beside_the_shift || ((own || marks.is_the_sessions_end) && !to_a_person)
                });
        settled_by_the_gateway
            && marks.outcome_unknown
            && !marks.rebuilt_by_a_start
            && !marks.left_to_a_person
    }

    /// Which code refuses a request for `doc` (`cash_out` leaves the drawer); `None`: the write path
    /// takes it. The ORDER is what the cashier is told first when several refuse at once, and it is
    /// written out here, from `docs/integration/external-register-contract.md` §7.3 / §8 (the codes
    /// and what the program does with each), `inline::run_staged` and `stage_acquire.rs`: the numbers
    /// of [`Self::refusal_before_the_limits`], the time limits ([`Self::judge_time`]), then those of
    /// [`Self::refusal_after_the_limits`].
    pub fn refusal_code(&self, doc: DocType, cash_out: i64) -> Option<&'static str> {
        self.refusal_before_the_limits(doc)
            .or_else(|| self.time_would_refuse(doc))
            .or_else(|| self.refusal_after_the_limits(doc, cash_out))
    }

    /// What refuses a request for `doc` whatever the clock says. The node and the shift are asked
    /// again by the write path's own transaction, but the time gate stands aside for them:
    ///
    ///  1. a deregistered register — nothing helps, whatever else is true (the conversion's own
    ///     refusals, the empty drawer's among them, are given before any of this: `paid_refusal`);
    ///     then another cashier's document in the opener's shift, in any mode of the node
    ///     (`inline::run`: before the codes, the BEGIN and the mint);
    ///  2. a Z over a shift in manual reconciliation by an ordinary cashier: only a senior one can
    ///     take it (the release), whatever the node's mode;
    ///  3. a Z with no shift on record at all;
    ///  4. a Z the shift would take, while a receipt of the shift is not settled. A Z over a CLOSED
    ///     (or closing) shift is refused by the shift: waiting for its receipts leads nowhere;
    ///  5. the offline codes the shift's close needs, for every document but the close itself;
    ///  6. the node, 7. the shift.
    pub fn refusal_before_the_limits(&self, doc: DocType) -> Option<&'static str> {
        let opens = doc == DocType::ShiftOpen;
        let closes = matches!(doc, DocType::ZReport | DocType::ShiftClose);
        let offline = matches!(self.mode, NodeMode::Offline | NodeMode::GoingOffline);
        let by_the_shift = Self::shift_refusal(doc, self.shift_state, offline);
        let before_the_node = if self.mode == NodeMode::Deregistered {
            Some("REGISTER_DEREGISTERED")
        } else if let Some(code) = self.signer_refusal(doc) {
            Some(code)
        } else if closes && self.shift_state == ShiftState::RequiresManualReconciliation {
            Some("SHIFT_RELEASE_NEEDS_SENIOR_CASHIER")
        } else if closes && !self.current_shift_known {
            Some("NO_OPEN_SHIFT")
        } else if closes && by_the_shift.is_none() && self.has_z_quiescence_blocker() {
            Some("Z_QUIESCENCE_PENDING")
        } else if self.suspected && !offline {
            // The codes are not counted for a register the suspicion refuses everything to; one
            // that works offline spends them as ever.
            None
        } else if !closes && self.close_reserve_refuses(doc) {
            Some(if opens {
                "OFFLINE_CODES_TOO_FEW_FOR_SHIFT"
            } else {
                "OFFLINE_CODE_RESERVE_HELD"
            })
        } else {
            None
        };
        before_the_node
            .or_else(|| self.node_refusal())
            .or(by_the_shift)
    }

    /// What refuses a request for `doc` that the register's node and shift would take and no time
    /// limit stopped:
    ///
    ///  8. an offline open by a cashier whose shift is open on another register;
    ///  9. the codes for the session's BEGIN and the document behind it (a delivery in flight
    ///     stands in the BEGIN's way too);
    /// 10. an open beside a closing shift that is not this session's own;
    /// 11. an offline shift document with no session, or no code left;
    /// 12. an online document while an earlier one is not issued, 13. the cash it takes out.
    fn refusal_after_the_limits(&self, doc: DocType, cash_out: i64) -> Option<&'static str> {
        let opens = doc == DocType::ShiftOpen;
        let closes = matches!(doc, DocType::ZReport | DocType::ShiftClose);
        let offline = matches!(self.mode, NodeMode::Offline | NodeMode::GoingOffline);
        let online = self.mode == NodeMode::Online;
        let in_session = offline && self.session == Some(OfflineSessionState::Open);
        let beside = opens && self.shift_state == ShiftState::ClosingLocalPendingDrain;
        let brings_the_begin = in_session && !self.session_has_begin && !beside;
        let not_this_sessions_close = beside && self.undelivered_close_in_open_session().is_none()
            || opens && !beside && !self.detached.is_empty();
        let of_the_shift = offline && (opens || closes);
        if opens && offline && self.cashier_busy_elsewhere {
            Some("CASHIER_SHIFT_OPEN_ELSEWHERE")
        } else if brings_the_begin && self.fence_active {
            Some("OFFLINE_SESSION_BEGIN_PENDING")
        } else if brings_the_begin && self.codes_too_few_for_a_begin() {
            Some(if closes {
                "OFFLINE_CODES_TOO_FEW_TO_CLOSE"
            } else {
                "OFFLINE_SESSION_BEGIN_PENDING"
            })
        } else if not_this_sessions_close {
            Some("SHIFT_CLOSING_IN_FLIGHT")
        } else if of_the_shift && !in_session {
            Some("OFFLINE_LIFECYCLE_NO_SESSION")
        } else if of_the_shift && self.session_has_begin && self.codes_consumed >= self.codes_issued
        {
            Some("OFFLINE_LIFECYCLE_POOL_EMPTY")
        } else if online && self.has_write_gate_blocker() {
            Some("WRITE_GATE_SIBLING_PENDING")
        } else if online && cash_out > 0 && self.cash_on_hand() < cash_out {
            Some("CASH_INSUFFICIENT_IN_LEASE")
        } else {
            None
        }
    }

    fn judge_limits(&mut self, doc: DocType) -> Option<&'static str> {
        use crate::time_model::{
            kyiv_month_key, verdict, Crossing, MONTH_LIMIT_SECONDS, SESSION_LIMIT_SECONDS,
        };
        if !crate::time_model::refused_past_a_limit(doc) {
            return None;
        }
        let shift = self
            .time
            .shift_seconds()
            .filter(|_| crate::time_model::judged_by_the_shift_clock(doc));
        let (session, month) = if self.mode == NodeMode::Online {
            (None, None)
        } else {
            (
                self.time.session_seconds(self.session),
                Some(
                    self.time
                        .month_seconds(&self.docs, &self.offline_origin_lnds),
                ),
            )
        };
        if let Some(code) = verdict(shift, session, month, self.time.lifted) {
            self.time.refusal = Some(code);
            return Some(code);
        }
        if self.time.lifted.session_36h && session.is_some_and(|s| s >= SESSION_LIMIT_SECONDS) {
            let open = self.time.sessions.len().saturating_sub(1);
            self.time.crossings.insert(Crossing::Session(open));
        }
        if self.time.lifted.month_168h && month.is_some_and(|s| s >= MONTH_LIMIT_SECONDS) {
            let key = kyiv_month_key(self.time.now);
            self.time.crossings.insert(Crossing::Month(key));
        }
        None
    }

    /// Would the time limits refuse a request of `doc` now? [`Self::judge_time`] on a copy:
    /// nothing recorded.
    pub fn time_would_refuse(&self, doc: DocType) -> Option<&'static str> {
        self.clone().judge_time(doc)
    }

    /// The cash a request of `op` takes out of the drawer (what the drawer floor is judged by).
    pub fn cash_out_of(&self, op: &Op) -> i64 {
        let of = |money: Result<ReceiptMoney, &'static str>| money.map_or(0, |m| m.cash_out());
        match op {
            Op::OnlineReturn(_)
            | Op::OfflineReturn
            | Op::OnlineServiceOut(_)
            | Op::OfflineServiceOut
            | Op::OnlineEpz(_)
            | Op::OfflineEpz => CASH_AMOUNT_KOP,
            Op::PaidReturn(shape) => of(paid_return_money(*shape)),
            Op::Rounded(r, _) if r.is_return => of(rounded_money(r, self.drawer_as_read())),
            _ => 0,
        }
    }

    /// The offline close reserve's refusal of a document (`inline::
    /// enforce_offline_close_reserve`): an offline register, a shift that still owes its Z — for a
    /// shift open, the shift it opens, where its guard lets it —, an OPEN session, and too few free
    /// codes ([`Self::offline_close_reserve_held`]).
    pub fn close_reserve_refuses(&self, doc: DocType) -> bool {
        let owes_a_z = if doc == DocType::ShiftOpen {
            Self::shift_refusal(doc, self.shift_state, true).is_none()
        } else {
            matches!(
                self.shift_state,
                ShiftState::Opened | ShiftState::OpenedLocalPendingDrain
            )
        };
        matches!(self.mode, NodeMode::Offline | NodeMode::GoingOffline)
            && owes_a_z
            && self.session == Some(OfflineSessionState::Open)
            && self.offline_close_reserve_held()
    }

    /// The document an op's request brings to the time gate, the gates before it passed
    /// (`None`: it reaches no time gate, or an earlier refusal the model predicts stops it). The
    /// ops whose interpreter arm forces a state first (`SellWithClosedShift`,
    /// `OfflineSellDuringGoingOnline`) judge in their own arms, after the force.
    pub fn time_judged_doc(&self, op: &Op) -> Option<DocType> {
        use crate::op::Stage;
        match op {
            Op::OnlineSell(_)
            | Op::OfflineSell
            | Op::Crash(Stage::Send | Stage::Kvt1)
            | Op::CrashSend(_) => Some(DocType::Sell),
            Op::OnlineReturn(_) | Op::OfflineReturn => Some(DocType::Return),
            // The service cash and cash advance arms send a request only on the node mode of
            // their lane (the interpreter refuses them otherwise, before the write path).
            Op::OnlineServiceIn(_) if self.mode == NodeMode::Online => Some(DocType::ServiceIn),
            Op::OfflineServiceIn if self.mode == NodeMode::Offline => Some(DocType::ServiceIn),
            Op::OnlineServiceOut(_) if self.mode == NodeMode::Online => Some(DocType::ServiceOut),
            Op::OfflineServiceOut if self.mode == NodeMode::Offline => Some(DocType::ServiceOut),
            Op::OnlineEpz(_) if self.mode == NodeMode::Online => Some(DocType::CashAdvanceEpz),
            Op::OfflineEpz if self.mode == NodeMode::Offline => Some(DocType::CashAdvanceEpz),
            Op::OnlineShiftOpen(_) if self.mode == NodeMode::Online => Some(DocType::ShiftOpen),
            Op::OfflineShiftOpen if self.mode == NodeMode::Offline => Some(DocType::ShiftOpen),
            // The interpreter refuses the probe off-line, the conversion refuses the violations —
            // both before the write path.
            Op::L5Probe(L5Kind::Valid) if self.mode == NodeMode::Online => Some(DocType::Sell),
            Op::PaidSell(_) if paid_refusal(op, self.drawer_as_read()).is_none() => {
                Some(DocType::Sell)
            }
            Op::PaidReturn(_) if paid_refusal(op, self.drawer_as_read()).is_none() => {
                Some(DocType::Return)
            }
            Op::Rounded(r, _) if paid_refusal(op, self.drawer_as_read()).is_none() => {
                Some(if r.is_return {
                    DocType::Return
                } else {
                    DocType::Sell
                })
            }
            Op::DuplicateIdemKey => self.time.replay_doc,
            _ => None,
        }
    }

    /// PRRO_GATE-91b — what the automatic Z does on this register now, as the op the write path
    /// then runs (`write_path::auto_z`): `None` — not due (no closable shift — OPENED /
    /// OPENED_LOCAL_PENDING_DRAIN —, or the shift under 24 h: a shift with no SHIFT_OPEN document
    /// has no age); due — the shift's Z, dispatched by the node's mode like every request
    /// (`inline::run`). `Some(None)`: due on a node in another mode, which the model does not
    /// predict.
    pub fn auto_z_equivalent(&self) -> Option<Option<Op>> {
        if !matches!(
            self.shift_state,
            ShiftState::Opened | ShiftState::OpenedLocalPendingDrain
        ) {
            return None;
        }
        let age = self.time.shift_seconds()?;
        if age < crate::time_model::SHIFT_LIMIT_SECONDS {
            return None;
        }
        Some(match self.mode {
            NodeMode::Online => Some(Op::OnlineZReport(DpsScript::ack_path())),
            NodeMode::Offline => Some(Op::OfflineZReport),
            _ => None,
        })
    }

    /// Fixture: an ONLINE node with an open shift, no offline session, genesis
    /// seed, lnd counting from 1.
    pub fn new_online_open_shift() -> Self {
        Self {
            time: crate::time_model::TimeModel::online(),
            seed: None,
            next_lnd: 1,
            shift_state: ShiftState::Opened,
            mode: NodeMode::Online,
            session: None,
            codes_issued: 0,
            ambiguous_t112_count: 0,
            peer_seen: BTreeSet::new(),
            codes_consumed: 0,
            docs: BTreeMap::new(),
            doc_prev: BTreeMap::new(),
            shift_lifecycle_lnds: BTreeSet::new(),
            shift_open_lnds: BTreeSet::new(),
            offline_origin_lnds: BTreeSet::new(),
            boundary_lnds: BTreeSet::new(),
            numbered_lnds: BTreeSet::new(),
            session_has_begin: false,
            session_has_end: false,
            end_refused: false,
            opening_cash_kop: 0,
            cash_by_lnd: BTreeMap::new(), // L0: opening = 0 (first shift; carry is L3/L4)
            carry_cash_kop: 0,            // L0: no prior CLOSED shift → carry 0
            carries_cash: false,          // 052: prod's default (RESET)
            held_reservation: None,
            peer_tip: None,
            peer_unknown: false,
            pending_t112: None,
            settled_before_document: None,
            current_shift_known: true,
            suspected: false,
            fence_active: false,
            hold_marks: HoldMarks::default(),
            cashier_busy_elsewhere: false,
            drain_stop_from: None,
            ruled_out_lnds: BTreeSet::new(),
            session_from_lnd: None,
            forms_by_lnd: BTreeMap::new(),
            z_forms_predicted: BTreeMap::new(),
            rounding_by_lnd: BTreeMap::new(),
            z_rounding_predicted: BTreeMap::new(),
            detached: Vec::new(),
            named: Some(FIXTURE_CASHIER.to_string()),
            opener: FIXTURE_CASHIER.to_string(),
            fn_id: DEFAULT_FN.to_string(),
        }
    }

    /// Fixture: ONLINE node with no open shift.
    pub fn new_online_closed_shift() -> Self {
        Self {
            time: crate::time_model::TimeModel::online(),
            seed: None,
            next_lnd: 1,
            shift_state: ShiftState::Closed,
            mode: NodeMode::Online,
            session: None,
            codes_issued: 0,
            ambiguous_t112_count: 0,
            peer_seen: BTreeSet::new(),
            codes_consumed: 0,
            docs: BTreeMap::new(),
            doc_prev: BTreeMap::new(),
            shift_lifecycle_lnds: BTreeSet::new(),
            shift_open_lnds: BTreeSet::new(),
            offline_origin_lnds: BTreeSet::new(),
            boundary_lnds: BTreeSet::new(),
            numbered_lnds: BTreeSet::new(),
            session_has_begin: false,
            session_has_end: false,
            end_refused: false,
            opening_cash_kop: 0,
            cash_by_lnd: BTreeMap::new(), // L0: no open shift → no cash-on-hand
            carry_cash_kop: 0,            // L0: no prior CLOSED shift → carry 0
            carries_cash: false,          // 052: prod's default (RESET)
            held_reservation: None,
            peer_tip: None,
            peer_unknown: false,
            pending_t112: None,
            settled_before_document: None,
            current_shift_known: true,
            suspected: false,
            fence_active: false,
            hold_marks: HoldMarks::default(),
            cashier_busy_elsewhere: false,
            drain_stop_from: None,
            ruled_out_lnds: BTreeSet::new(),
            session_from_lnd: None,
            forms_by_lnd: BTreeMap::new(),
            z_forms_predicted: BTreeMap::new(),
            rounding_by_lnd: BTreeMap::new(),
            z_rounding_predicted: BTreeMap::new(),
            detached: Vec::new(),
            named: Some(FIXTURE_CASHIER.to_string()),
            opener: FIXTURE_CASHIER.to_string(),
            fn_id: DEFAULT_FN.to_string(),
        }
    }

    /// Fixture: an OFFLINE node with an open shift + an OPEN offline session
    /// carrying `codes` issued offline codes (the offline lane is entered by
    /// fixture, spec §5 — there is no `go_offline` op).
    pub fn new_offline_open_shift(codes: i64) -> Self {
        Self {
            time: crate::time_model::TimeModel::offline_fixture(),
            seed: None,
            next_lnd: 1,
            shift_state: ShiftState::Opened,
            mode: NodeMode::Offline,
            session: Some(OfflineSessionState::Open),
            codes_issued: codes,
            ambiguous_t112_count: 0,
            peer_seen: BTreeSet::new(),
            codes_consumed: 0,
            docs: BTreeMap::new(),
            doc_prev: BTreeMap::new(),
            shift_lifecycle_lnds: BTreeSet::new(),
            shift_open_lnds: BTreeSet::new(),
            offline_origin_lnds: BTreeSet::new(),
            boundary_lnds: BTreeSet::new(),
            numbered_lnds: BTreeSet::new(),
            session_has_begin: false,
            session_has_end: false,
            end_refused: false,
            opening_cash_kop: 0,
            cash_by_lnd: BTreeMap::new(), // L0: opening = 0 (first shift)
            carry_cash_kop: 0,            // L0: no prior CLOSED shift → carry 0
            carries_cash: false,          // 052: prod's default (RESET)
            held_reservation: None,
            peer_tip: None,
            peer_unknown: false,
            pending_t112: None,
            settled_before_document: None,
            current_shift_known: true,
            suspected: false,
            fence_active: false,
            hold_marks: HoldMarks::default(),
            cashier_busy_elsewhere: false,
            drain_stop_from: None,
            ruled_out_lnds: BTreeSet::new(),
            session_from_lnd: None,
            forms_by_lnd: BTreeMap::new(),
            z_forms_predicted: BTreeMap::new(),
            rounding_by_lnd: BTreeMap::new(),
            z_rounding_predicted: BTreeMap::new(),
            detached: Vec::new(),
            named: Some(FIXTURE_CASHIER.to_string()),
            opener: FIXTURE_CASHIER.to_string(),
            fn_id: DEFAULT_FN.to_string(),
        }
    }

    /// Fixture: OFFLINE node with no open shift and an OPEN offline session.
    pub fn new_offline_closed_shift(codes: i64) -> Self {
        Self {
            time: crate::time_model::TimeModel::offline_fixture(),
            seed: None,
            next_lnd: 1,
            shift_state: ShiftState::Closed,
            mode: NodeMode::Offline,
            session: Some(OfflineSessionState::Open),
            codes_issued: codes,
            ambiguous_t112_count: 0,
            peer_seen: BTreeSet::new(),
            codes_consumed: 0,
            docs: BTreeMap::new(),
            doc_prev: BTreeMap::new(),
            shift_lifecycle_lnds: BTreeSet::new(),
            shift_open_lnds: BTreeSet::new(),
            offline_origin_lnds: BTreeSet::new(),
            boundary_lnds: BTreeSet::new(),
            numbered_lnds: BTreeSet::new(),
            session_has_begin: false,
            session_has_end: false,
            end_refused: false,
            opening_cash_kop: 0,
            cash_by_lnd: BTreeMap::new(), // L0: no open shift
            carry_cash_kop: 0,            // L0: no prior CLOSED shift → carry 0
            carries_cash: false,          // 052: prod's default (RESET)
            held_reservation: None,
            peer_tip: None,
            peer_unknown: false,
            pending_t112: None,
            settled_before_document: None,
            current_shift_known: true,
            suspected: false,
            fence_active: false,
            hold_marks: HoldMarks::default(),
            cashier_busy_elsewhere: false,
            drain_stop_from: None,
            ruled_out_lnds: BTreeSet::new(),
            session_from_lnd: None,
            forms_by_lnd: BTreeMap::new(),
            z_forms_predicted: BTreeMap::new(),
            rounding_by_lnd: BTreeMap::new(),
            z_rounding_predicted: BTreeMap::new(),
            detached: Vec::new(),
            named: Some(FIXTURE_CASHIER.to_string()),
            opener: FIXTURE_CASHIER.to_string(),
            fn_id: DEFAULT_FN.to_string(),
        }
    }

    /// The model's offline-origin "issued" set — the model-local FORK
    /// `MODEL_OFFLINE_ISSUED_STATES`, guarded to equal the prod SSOT const (U1 D3).
    pub fn offline_issued_states() -> &'static [&'static str] {
        &MODEL_OFFLINE_ISSUED_STATES[..]
    }

    /// Offline-origin "issued" membership, from the model-local fork (U1 D3).
    pub fn is_offline_origin_issued(state: DocState) -> bool {
        MODEL_OFFLINE_ISSUED_STATES.contains(&state.as_str())
    }

    /// The model's ONLINE-origin seed-advance set (A.3 advance-at-SEND / C6): an
    /// online doc advances the FN chain seed once it crosses the SEND boundary
    /// (`Sent`+), NOT only at `ACK`.  This is the ONLINE counterpart of
    /// `is_offline_origin_issued` (the offline arm, U1 D3).  The single SSOT for
    /// the model's online advance decision — `apply_sell` calls it, and the D7
    /// tooth cross-checks it against prod `fiscal_documents::is_issued` under the
    /// physical sfn-coupling (so a drift on either side turns the tooth RED).
    pub fn online_origin_advances_seed(state: DocState) -> bool {
        matches!(
            state,
            DocState::Sent | DocState::Kvt1 | DocState::Kvt2 | DocState::Ack
        )
    }

    /// bd `PRRO_GATE-6hl` — the model's mirror of prod `fiscal_documents::counted_in_turnover`:
    /// **is this document part of the shift's turnover right now?**
    ///
    /// Structurally the SAME three-part rule as prod, expressed through the model's OWN lane
    /// SSOTs so it cannot drift from the seed predicates the mint sites already use:
    ///
    /// ```text
    /// counted := state ∈ {ACK, OFFLINE_LOCAL_ACK}                       // the old literal
    ///         || ( model_is_issued(state, origin) && state ∉ {REJECTED, RMR} )
    /// ```
    ///
    /// The `origin` argument replaces prod's physical discriminators: an offline-origin doc is
    /// the one that got an `offline_fiscal_no` (the model tracks it in `offline_origin_lnds`),
    /// and the online arm keys on `server_fiscal_no`, which A.3 stamps at the `Sending → Sent`
    /// CAS — exactly the set `online_origin_advances_seed` names.  The parity is a TOOTH, not a
    /// convention: `teeth_6hl_turnover_matches_prod_counted_in_turnover` asserts this fn equals prod's
    /// for every `DocState` × lane under that physical coupling, so a drift on EITHER side is RED.
    pub fn counted_in_turnover(state: DocState, offline_origin: bool) -> bool {
        let issued = if offline_origin {
            Self::is_offline_origin_issued(state)
        } else {
            Self::online_origin_advances_seed(state)
        };
        matches!(state, DocState::Ack | DocState::OfflineLocalAck)
            || (issued
                && !matches!(
                    state,
                    DocState::Rejected | DocState::RequiresManualReconciliation
                ))
    }

    /// bd `PRRO_GATE-6hl` — is the document at `lnd` counted in turnover in its CURRENT state?
    /// `None` in `docs` (a doc the model never minted) counts as not-counted.
    fn doc_counted_in_turnover(&self, lnd: i64) -> bool {
        self.docs.get(&lnd).is_some_and(|state| {
            Self::counted_in_turnover(*state, self.offline_origin_lnds.contains(&lnd))
        })
    }

    /// bd `PRRO_GATE-6hl` — the DERIVED drawer (INV-21 / the X-report `cash_on_hand_kop`).
    ///
    /// The model's twin of prod `cash_on_hand_for_fn`: the open shift's opening anchor plus the
    /// cash legs of exactly those documents whose CURRENT state is turnover-counted.  There is no
    /// accumulator to keep in step — a state edge in either direction is reflected on the next
    /// read, which is precisely how production behaves.
    pub fn cash_on_hand(&self) -> i64 {
        self.opening_cash_kop + self.counted_cash_legs()
    }

    /// Paid receipts — the drawer as production READS it (`cash_on_hand_for_fn`): the shift
    /// `node_state` points at, unless that shift is CLOSED / in manual reconciliation / ERROR /
    /// CREATED, when there is no open drawer and the read is 0.  [`Self::cash_on_hand`] keeps
    /// the closed shift's legs (the X report never reads them: it refuses with no open shift);
    /// the RETURN's drawer floor and the harness's drawer checks read this one.
    pub fn drawer_as_read(&self) -> i64 {
        if self.drawer_is_open() {
            self.cash_on_hand()
        } else {
            0
        }
    }

    /// Is there an open drawer to read — `cash_on_hand_for_fn`'s shift predicate?
    pub fn drawer_is_open(&self) -> bool {
        !matches!(
            self.shift_state,
            ShiftState::Closed
                | ShiftState::RequiresManualReconciliation
                | ShiftState::Error
                | ShiftState::Created
        )
    }

    /// Paid receipts — the payment forms a Z built NOW would carry: every current-shift receipt
    /// counted in turnover, its forms summed per `(type_code, name)` (sorted; a form whose in and
    /// out are both zero makes no row).  The model's twin of the Z aggregation, from the forms it
    /// recorded at each receipt's mint.
    pub fn predicted_z_forms(&self) -> Vec<ZForm> {
        let mut by_form: BTreeMap<(String, String), (i64, i64)> = BTreeMap::new();
        for (lnd, forms) in &self.forms_by_lnd {
            if !self.doc_counted_in_turnover(*lnd) {
                continue;
            }
            for (code, name, inn, out) in forms {
                let e = by_form.entry((code.clone(), name.clone())).or_default();
                e.0 += inn;
                e.1 += out;
            }
        }
        by_form
            .into_iter()
            .filter(|(_, (inn, out))| *inn != 0 || *out != 0)
            .map(|((code, name), (inn, out))| (code, name, inn, out))
            .collect()
    }

    /// Cash rounding — `[sales down, sales up, returns down, returns up]`, each a positive sum
    /// (`SMIM`, `SMIP`, `SMOM`, `SMOP`), over the receipts [`Self::predicted_z_forms`] counts.
    /// All of it is on the cash form of the converted receipts ([`CASH_FORM_NAME`]).
    pub fn predicted_z_rounding(&self) -> [i64; 4] {
        let mut four = [0; 4];
        for (lnd, (is_return, kop)) in &self.rounding_by_lnd {
            if self.doc_counted_in_turnover(*lnd) {
                four[2 * usize::from(*is_return) + usize::from(*kop > 0)] += kop.abs();
            }
        }
        four
    }

    /// The Z minted at `lnd` as the model builds it now.
    fn predict_z(&mut self, lnd: i64) {
        self.z_forms_predicted.insert(lnd, self.predicted_z_forms());
        self.z_rounding_predicted
            .insert(lnd, self.predicted_z_rounding());
    }

    /// bd `PRRO_GATE-6hl` — the shift-aggregate half of `cash_on_hand()`: the legs of the
    /// currently-counted documents, WITHOUT the opening anchor (which `adopt_cash` solves for).
    fn counted_cash_legs(&self) -> i64 {
        self.cash_by_lnd
            .iter()
            .filter(|(lnd, _)| self.doc_counted_in_turnover(**lnd))
            .map(|(_, delta)| *delta)
            .sum()
    }

    fn shift_is_open(&self) -> bool {
        matches!(
            self.shift_state,
            ShiftState::Opened | ShiftState::OpenedLocalPendingDrain
        )
    }

    /// T2 (RULING 3.5) — does the offline code CLOSE-RESERVE gate refuse an ordinary offline
    /// document now? Mirrors prod `enforce_offline_close_reserve` past its scope checks (the
    /// callers have established: mode Offline, session Open, and a shift that owes a Z — the
    /// open shift for an ordinary document, the shift a CLOSED register's offline SHIFT_OPEN
    /// opens (operator's decision 2 of 2026-12-20) — so the Z term is 1):
    ///   reserve = (this session's BEGIN missing ? 1 : 0) + 1 (the Z) + 1 (the BEGIN of a next
    ///   session);  refuse ⟺ free_codes < 1 + reserve
    /// BEGIN "present" == `session_has_begin` (the model's ISSUED-BEGIN flag). Boundary
    /// hand-off (as prod): an EMPTY pool with no BEGIN yet is the lazy-BEGIN pre-mint guard's
    /// domain (503 `OFFLINE_SESSION_BEGIN_PENDING`), so the gate defers — both predict
    /// `NoMutation`; the branch keeps exact parity with prod's ordering. The gate still owns
    /// `free == 0` with a BEGIN already present. Invariant: «a shift is NEVER wedged
    /// un-closable for lack of a code».
    fn offline_close_reserve_held(&self) -> bool {
        let free_codes = self.codes_issued - self.codes_consumed;
        if free_codes == 0 && !self.session_has_begin {
            return false;
        }
        let reserve = i64::from(!self.session_has_begin) + 1 + 1;
        free_codes < 1 + reserve
    }

    /// PRRO_GATE-03el — is the document that would open the session (its BEGIN not issued)
    /// refused before the BEGIN is minted? Mirrors prod `ensure_offline_session_begin`: the pool
    /// must hold the BEGIN's code and the document's own, else neither is minted, whatever the
    /// document's type. For a document held to the close reserve that has answered first already.
    fn codes_too_few_for_a_begin(&self) -> bool {
        let free_codes = self.codes_issued - self.codes_consumed;
        free_codes < 1 + 1
    }

    /// The OBSERVABLE consumed-code count — the CUMULATIVE `COUNT(*) WHERE
    /// consumed_at IS NOT NULL`, `None` when zero — matching
    /// `FuzzCtx::read_codes_consumed` (the value the real `ObservedDoc` carries).
    /// The real side reports this for EVERY doc, online or offline, so an online
    /// sell that FOLLOWS an offline sell still observes the earlier consumption;
    /// the model must report the same cumulative number, not a per-op `None`.
    fn code_consumed_observable(&self) -> Option<i64> {
        (self.codes_consumed > 0).then_some(self.codes_consumed)
    }

    /// The shift states the REAL drain runs on (`backlog_drain.rs` SW-3 fail-loud
    /// at the escalate seam: "the drain only runs on active Opened/pending-drain
    /// shifts").  On any OTHER state (e.g. a `SellWithClosedShift`-closed shift)
    /// a drain that hits a reject FAILS LOUD (`BootError::Internal` structural
    /// drift) — outside the model's clean predictive scope, so the model defers
    /// to Fault there.  `RequiresManualReconciliation` is handled separately (the
    /// AUD-K8-1 NoMutation teeth guard), so it is intentionally NOT eligible here.
    fn shift_is_drain_eligible(&self) -> bool {
        matches!(
            self.shift_state,
            ShiftState::Opened
                | ShiftState::OpenedLocalPendingDrain
                | ShiftState::ClosingLocalPendingDrain
        )
    }

    /// Apply one op, mutating the model and returning the predicted outcome.
    pub fn apply(&mut self, op: &Op) -> ExpectedOutcome {
        // PRRO_GATE-91b — a request past a time limit is refused row-less before anything is
        // minted (`inline::enforce_time_budgets`, in the pre-mint lane after the close reserve).
        self.time.refusal = None;
        self.settled_before_document = None;
        // bd PRRO_GATE-6ax5 — a deregistered register: every request is refused before any other
        // rule is asked, no loop, start or operator action touches it, nothing leaves the state.
        // Only the clock goes on.
        if self.mode == NodeMode::Deregistered {
            if let Op::AdvanceClock(seconds) = op {
                self.time.advance(*seconds);
            }
            return ExpectedOutcome::NoMutation;
        }
        if let Some(doc) = self.time_judged_doc(op) {
            if self.signer_refusal(doc).is_some() || self.judge_time(doc).is_some() {
                return ExpectedOutcome::NoMutation;
            }
        }
        if self.reaches_the_document_step(op) {
            self.settle_before_online_document();
        }
        match op {
            // The clock moves; nothing reaches the gateway.
            Op::AdvanceClock(seconds) => {
                self.time.advance(*seconds);
                ExpectedOutcome::NoMutation
            }
            // The automatic Z (`App::auto_z_close_over_limit_for_fn`): the shift's Z when due.
            Op::AutoZTick => match self.auto_z_equivalent() {
                None => ExpectedOutcome::NoMutation,
                Some(Some(z)) => self.apply(&z),
                Some(None) => ExpectedOutcome::Fault,
            },
            // T=112 replenish — no doc, no lnd; the seed and the code pool move (bd hpc).
            Op::Replenish(leaf) => self.apply_replenish(*leaf),
            // A "sell" outcome is determined by the NODE MODE, not the op name —
            // the interpreter runs `inline::run`, which dispatches by mode
            // (OnlineSell on an Offline node issues offline; OfflineSell on an
            // Online node is a mis-targeted online sell).  Both route through
            // `apply_sell`; OfflineSell carries no wire script.
            Op::OnlineSell(script) => self.apply_sell(script, false),
            Op::OfflineSell => self.apply_sell(&DpsScript(Vec::new()), false),
            // PR-R-fuzz — a RETURN is chain-wise identical to a SELL (§ apply_return):
            // same mode-dispatch, same lnd/seed/code bookkeeping.
            Op::OnlineReturn(script) => self.apply_return(script),
            Op::OfflineReturn => self.apply_return(&DpsScript(Vec::new())),
            // L3 service-io: online variant is wire-hitting; offline variant is
            // local-ack (same as OfflineSell/OfflineReturn — code consumed at OLA).
            // ServiceOut guard-3b is IN-LEASE ONLINE-ONLY; the offline lane uses
            // the pre-inbox L1 guard only — we do not model in-lease refusal here.
            Op::OnlineServiceIn(script) => self.apply_service_io(script, false),
            Op::OnlineServiceOut(script) => self.apply_service_io(script, true),
            Op::OfflineServiceIn => self.apply_offline_service_io(false),
            Op::OfflineServiceOut => self.apply_offline_service_io(true),
            Op::OnlineShiftOpen(script) => self.apply_online_shift_open(script),
            Op::OfflineShiftOpen => self.apply_offline_shift_open(),
            Op::OnlineZReport(script) => self.apply_online_z_report(script),
            Op::OfflineZReport => self.apply_offline_z_report(),
            // EPZ — видача готівки за ЕПЗ.  Online: wire-hitting cash-OUT (same
            // lnd/seed bookkeeping as ServiceOut, minus epz_out).  Offline:
            // local-ack (mirror OfflineServiceOut).
            Op::OnlineEpz(script) => self.apply_epz(script),
            Op::OfflineEpz => self.apply_offline_epz(),
            // L6 — X-report: a pure read.  Predicts NoMutation UNCONDITIONALLY
            // (nothing changes: no lnd, no seed, no code, no doc, no shift state)
            // — the model DELIBERATELY does not branch on shift/mode: even with
            // no open shift the prod read is a row-less 422, still a NoMutation.
            // The turnover-snapshot equality (cash-on-hand == self.cash_on_hand())
            // is asserted by the harness via `check_x_report_turnover`.
            Op::XReport => self.apply_x_report(),
            // L5 — input-guard probe.  ONLINE-ONLY: the L5 guards are ingress-layer
            // input validation and the interpreter refuses the probe on any
            // non-online node (the amount guards are orthogonal to offline
            // issuance) → NoMutation off-line, for EVERY kind.  On an online node:
            // the FOUR violation kinds are refused fail-closed PRE-INBOX by
            // `convert.rs` (G1..G4) — no inbox row, no fiscal_documents row, no
            // lnd/seed/code → NoMutation.  This prediction is INDEPENDENT of prod
            // (it follows from the guard's fail-closed contract, not from mirroring
            // the impl): reverting a prod guard makes convert admit + issue → prod
            // mints a row the model says must not exist → the harness's
            // ExpectedNoMutation "minted no row" assertion RED (the real teeth).
            // `Valid` (online) converts successfully and issues like an ordinary
            // online SELL (ack_path).
            Op::L5Probe(kind) => {
                if self.mode != NodeMode::Online {
                    ExpectedOutcome::NoMutation
                } else if *kind == L5Kind::Valid {
                    // Paid receipts: the probe's leg sits in the "Готівка" slot (it converts), not
                    // the fixture's "Cash" — the drawer is the same, the Z form row is not.
                    self.apply_receipt(&DpsScript::ack_path(), false, l5_valid_money())
                } else {
                    ExpectedOutcome::NoMutation
                }
            }
            // Paid receipts (audit row 20) — through the conversion, then the write path by the
            // node's mode (the wire script is the clean link: the paid shape is orthogonal to the
            // wire).  A conversion refusal mints nothing; so does the RETURN's drawer floor, which
            // the conversion checks in EVERY mode (`convert.rs` INV-21 L1 — before the write path's
            // own in-lease check online).
            // Lost answer (audit row 10) — one held-resolver pass. With no hold resting it reads
            // nothing that moves and makes no wire call (`resolve_held_for_fn` → `Ok(None)`).
            // With one, what it does turns on the peer's truth and the resend's leaf — the model
            // adopts the outcome (Fault), and the harness holds the resolver to its rules against
            // the simulated server (`held_resolve_checks`: one pass resends at most once, at most
            // three wire attempts per document, never a document the server holds, no acceptance
            // the server cannot show).
            Op::HeldResolve(_) => {
                if self.held_reservation.is_none() {
                    ExpectedOutcome::NoMutation
                } else {
                    ExpectedOutcome::Fault
                }
            }
            Op::PaidSell(_) | Op::PaidReturn(_) => {
                if paid_refusal(op, self.drawer_as_read()).is_some() {
                    return ExpectedOutcome::NoMutation;
                }
                let (is_return, money) = match op {
                    Op::PaidSell(shape) => (false, paid_sell_money(*shape)),
                    Op::PaidReturn(shape) => (true, paid_return_money(*shape)),
                    _ => unreachable!(),
                };
                let money = money.expect("paid_refusal admitted the conversion");
                self.apply_receipt(&DpsScript::ack_path(), is_return, money)
            }
            // Cash rounding — through the ingress handler, then the write path like any receipt.
            Op::Rounded(r, script) => match rounded_money(r, self.drawer_as_read()) {
                Err(_) => ExpectedOutcome::NoMutation,
                Ok(money) => self.apply_receipt(script, r.is_return, money),
            },
            // The same key again: answered from what is stored, or refused as a conflict.
            Op::RoundedRepeat { .. } => ExpectedOutcome::NoMutation,
            // The advancing transition / drain ops predict a real ledger
            // mutation (PredictableMutating, NOT Fault).
            Op::GoOnline(script) => self.apply_go_online(script),
            Op::Drain(script) => self.apply_drain(script),
            // Faults / recovery: ground-truth re-synced by the Task 5 oracle.
            // RepeatReboot drives the boot seam too → also Fault (re-sync).
            // PHASE C-2's `CrashSend` is a `Crash(Send)` that also names the peer's truth — the
            // peer is ENVIRONMENT state with no ledger row, so it changes nothing about what the
            // model can predict of OUR side: still a Fault, re-adopted from the DB.
            Op::Crash(_) | Op::CrashSend(_) | Op::Reboot | Op::RepeatReboot => {
                ExpectedOutcome::Fault
            }
            // Re-entry ops that drive a REAL transition seam — mirror the seam:
            Op::RepeatDrain => self.apply_drain(&DpsScript(Vec::new())),
            Op::GoOnlineWithoutBacklog => self.apply_go_online(&DpsScript(Vec::new())),
            // Deliberately-adverse intents whose interpreter arm FORCES a state
            // before a refused sell — mirror the forced state (no fiscal
            // mutation), so the model stays in sync with reality:
            // Force GoingOnline; the sell is refused by the POST-SIGN dispatcher
            // (NodeGoingOnline), which leaves NO committed doc (verified via the
            // interpreter: the ledger is unchanged) — so mirror only the forced
            // mode, no fiscal mutation / no row.
            Op::OfflineSellDuringGoingOnline => {
                // CS-3 S7-1: mirror the interp — this adversarial force must NOT un-halt an
                // already-halted node (a held doc's STOP is only operator-cleared). When halted,
                // leave the halt; the sell is refused on STOP/BLOCKED just the same.
                if !matches!(self.mode, NodeMode::StopMode | NodeMode::Blocked) {
                    self.mode = NodeMode::GoingOnline;
                }
                // The node refuses the sale: no time limit is judged, no crossing recorded.
                ExpectedOutcome::NoMutation
            }
            Op::SellWithClosedShift => {
                self.force_every_shift_closed();
                // Refused for the shift, whatever its age (no limit is judged). The shift guard is
                // the acquire's: before it the sale still meets the step that settles a lost
                // code-request answer.
                self.settle_before_online_document();
                ExpectedOutcome::NoMutation
            }
            // A true replay (re-runs an already-DONE row) — no fiscal mutation.
            Op::DuplicateIdemKey => ExpectedOutcome::NoMutation,
            // CS-3 operator-completion (1b) — the generative release prediction. Finds the model's
            // HELD doc (≤1 by the fence), predicts a legal release (mutating self so the NEXT op sees
            // the un-halted node — the second half of the BRICK property) or a Refused completion
            // (origin cross-check / no hold), and returns `Release(Some|None)` for the release oracle.
            Op::OperatorComplete(kind) => self.apply_operator_complete(*kind),
            // Print oracle — a basket change touches no ledger state: what the later receipts
            // carry is their tax groups, and every basket totals `CASH_AMOUNT_KOP` in cash.
            Op::Basket(_) => ExpectedOutcome::NoMutation,
            // The next step's signature is what fails (`signing::Failing`).
            Op::KeyFails { .. } => ExpectedOutcome::NoMutation,
            // The verdict, from any mode: the mode and nothing else.
            Op::Deregister => {
                self.mode = NodeMode::Deregistered;
                ExpectedOutcome::NoMutation
            }
        }
    }

    /// The interpreter's hand before a `SellWithClosedShift`: every shift row of the register is
    /// closed, a detached one too.
    pub fn force_every_shift_closed(&mut self) {
        self.shift_state = ShiftState::Closed;
        self.detached.clear();
    }

    /// CS-3 operator-completion (1b) — predict + apply a completion against the model's HELD doc.
    ///
    /// The held doc is the single `Sending` doc (the fence enforces ≤1 active).  With no hold, or an
    /// origin cross-check contradiction, the completion is REFUSED (`Release(None)`) and `self` is
    /// UNCHANGED (the hold survives).  A legal completion RELEASES: the held doc transitions
    /// (`Sent` for Accepted / `RequiresManualReconciliation` otherwise), the node un-halts to the
    /// predicted mode (NEVER STOP_MODE — the anti-BRICK guarantee), and the seed advances for the
    /// seed-moving kinds (Accepted stamps the doc's chain tip; MacReseed re-bases).  Mutating `self`
    /// is what lets a SUBSEQUENT op issue again — the "next document passes" half of the property.
    /// bd `PRRO_GATE-6hl` — record `lnd`'s cash leg.  Called AT MINT, unconditionally on the
    /// document's landing state: whether the leg counts is `counted_in_turnover`'s job, re-asked on
    /// every read of `cash_on_hand()`.  There is deliberately NO inverse operation — the x5o
    /// `uncount_cash` it replaced existed only because the old accumulator had to be told, by hand,
    /// about each transition out of the counted set (and bd `PRRO_GATE-6hl` is what that costs when
    /// a new transition INTO the set appears and nobody adds the mirroring hook).
    fn record_cash(&mut self, lnd: i64, delta: i64) {
        self.cash_by_lnd.insert(lnd, delta);
    }

    /// Paid receipts — record a SELL / RETURN's money at mint: its drawer leg (net of change) and
    /// its Z form rows, both counted on every read by the document's state.
    fn record_receipt_money(&mut self, lnd: i64, money: &ReceiptMoney) {
        self.record_cash(lnd, money.cash);
        self.forms_by_lnd.insert(lnd, money.forms.clone());
        if money.rounding != 0 {
            self.rounding_by_lnd
                .insert(lnd, (money.cash < 0, money.rounding));
        }
    }

    /// The cash leg a document of `doc_type` carries — the model's mint rule keyed by KIND (the
    /// fixture's every payment is one cash form of `CASH_AMOUNT_KOP`): SELL / service-in bring cash
    /// in, RETURN / service-out / EPZ take it out, everything else moves none.  The same signs the
    /// `record_cash` mint sites use; the fault re-sync (`adopt_fault_deferred`) applies it to the
    /// documents a Fault op minted without a model prediction.  Exhaustive on purpose: a new
    /// document kind has to decide whether it moves the drawer.
    fn cash_leg_of(doc_type: DocType) -> Option<i64> {
        match doc_type {
            DocType::Sell | DocType::ServiceIn => Some(CASH_AMOUNT_KOP),
            DocType::Return | DocType::ServiceOut | DocType::CashAdvanceEpz => {
                Some(-CASH_AMOUNT_KOP)
            }
            DocType::ShiftOpen
            | DocType::ShiftClose
            | DocType::CashWithdrawal
            | DocType::XReport
            | DocType::ZReport
            | DocType::OfflineSessionBegin
            | DocType::OfflineSessionEnd => None,
        }
    }

    /// Peer-tip axis PHASE C (spec §8.1) — MINT a document into the model ledger, recording the
    /// chain link it was minted onto.
    ///
    /// `or_insert`, not `insert`: prod's `previous_hash` is written once and is immutable
    /// thereafter, so no later edge may rewrite it.  Plain state TRANSITIONS therefore keep calling
    /// `self.docs.insert` directly — that split is what makes "the link is recorded at mint, and
    /// only at mint" a greppable rule rather than a convention every future arm has to remember.
    fn mint_doc(&mut self, lnd: i64, state: DocState, previous_hash: Option<[u8; 32]>) {
        self.docs.insert(lnd, state);
        self.doc_prev.entry(lnd).or_insert(previous_hash);
    }

    /// Peer-tip axis PHASE C (spec §4 rows 1-4) — move the model's peer mirror for ONE online
    /// document send.  Called from every online arm at the point the wire outcome is decided, so a
    /// new online document type cannot be added without confronting what its send does to the peer.
    fn move_peer_for_online_send(&mut self, script: &DpsScript, unsigned_hash: [u8; 32]) {
        match online_peer_effect(script) {
            PeerEffect::Advance => self.peer_accepts(unsigned_hash),
            PeerEffect::Hold => {}
            PeerEffect::Declared => self.peer_accepts(DPS_RECOVERY_TIP),
            PeerEffect::Unknown => self.peer_unknown = true,
        }
    }

    /// bd `PRRO_GATE-h7b` — the peer ACCEPTS a tip: it becomes the peer's current one AND joins the
    /// set of values it would recognise later.
    ///
    /// One door for both effects on purpose. The defect this closes was born of exactly the split
    /// the obvious code would keep: the tip moved and nothing recorded that DPS now knows it, so a
    /// later replenish could not tell "stale but known" from "never seen" — and the live evidence
    /// says DPS treats those two oppositely.
    fn peer_accepts(&mut self, tip: [u8; 32]) {
        self.peer_seen.insert(tip);
        self.peer_tip = Some(tip);
        // 2026-12-21 — the peer's latest check is no longer the outstanding request once it takes
        // anything else. A `-12` only NAMES its tip (`DPS_RECOVERY_TIP`): it takes nothing, and
        // its latest check stays what it was.
        if let Some(pending) = self.pending_t112.as_mut() {
            if tip != pending.request && tip != DPS_RECOVERY_TIP {
                pending.peer_latest_is_request = false;
            }
        }
    }

    /// Peer-tip axis PHASE C (spec §8.3) — ADOPT the peer's tip from the harness.
    ///
    /// Everything else `adopt_fault_deferred` re-syncs is re-derived from the ledger; the peer is
    /// ENVIRONMENT state with no row to read, so it has to be handed over instead — the
    /// `sync_fence_active` pattern, and the same honesty boundary: across a fault window the
    /// harness verifies *given the peer state, the model behaves correctly*, not that the model
    /// would have derived that peer state itself.  Between faults the mirror is fully independent,
    /// which is where its teeth are.
    pub fn sync_peer_tip(&mut self, class: ModelTipClass, peer_saw_our_tip: bool) {
        // A hand-over, not a mover: whether the peer's latest check is still an outstanding code
        // request is read off the class — a document tip means it took one since; a non-document
        // tip is the request (or a tip a `-12` only declared, which leaves the latest check).
        let latest_was_request = self.pending_t112.map(|p| p.peer_latest_is_request);
        match class {
            ModelTipClass::Genesis => self.peer_tip = None,
            ModelTipClass::Doc(lnd) => self.peer_accepts(synth_unsigned_hash(lnd)),
            ModelTipClass::NonDoc => {
                self.peer_accepts(synth_unsigned_hash(ADOPTED_NON_DOC_ORDINAL))
            }
        }
        if let (Some(pending), Some(was)) = (self.pending_t112.as_mut(), latest_was_request) {
            pending.peer_latest_is_request = was && matches!(class, ModelTipClass::NonDoc);
        }
        // bd `PRRO_GATE-h7b` — the `seen` question is handed over for the same reason the tip is:
        // it is a fact about the environment, and across a fault window the model cannot re-derive
        // which of its symbols the peer would still recognise. Between faults it tracks the set
        // itself, which is where the independence lives.
        match self.seed {
            None => {}
            Some(seed) => {
                if peer_saw_our_tip {
                    self.peer_seen.insert(seed);
                } else {
                    self.peer_seen.remove(&seed);
                }
            }
        }
        self.peer_unknown = false;
    }

    /// bd `PRRO_GATE-6hl` — re-anchor the DERIVED drawer onto a real one (the fault re-sync).
    ///
    /// The model keeps its per-document legs (they stay live for future state edges) and moves the
    /// OPENING anchor to absorb whatever reality holds that those legs do not explain — a
    /// crash-completed doc the model never predicted, most of all.  Post-condition:
    /// `self.cash_on_hand() == real_cash`, exactly as the old scalar assignment guaranteed.
    ///
    /// The caller is responsible for re-scoping `cash_by_lnd` to reality's OPEN shift FIRST (see
    /// `adopt_fault_deferred`): the anchor absorbs the unexplained remainder, so a leg left in the
    /// map from a shift reality has since closed would be absorbed with the WRONG sign and then
    /// move the drawer again on its next state edge.
    pub fn adopt_cash(&mut self, real_cash: i64) {
        self.opening_cash_kop = real_cash - self.counted_cash_legs();
    }

    /// bd `PRRO_GATE-6hl` — a NEW shift's drawer: prod's aggregates are scoped to the open
    /// `shift_id`, so the prior shift's legs stop counting the moment a new shift opens, and the
    /// opening anchor becomes the carry (`shifts.cash_balance_kop` of the last REAL close) on a
    /// CARRY register, 0 on a RESET one (migration 052 — prod's `opening_for_new_shift`; the
    /// model spells the rule out itself rather than calling prod's `opening_kop`).
    fn open_shift_cash_anchor(&mut self) {
        self.cash_by_lnd.clear();
        self.forms_by_lnd.clear();
        self.rounding_by_lnd.clear();
        self.opening_cash_kop = if self.carries_cash {
            self.carry_cash_kop
        } else {
            0
        };
    }

    fn apply_operator_complete(&mut self, kind: OperatorResolutionKind) -> ExpectedOutcome {
        // A completion releases ONLY a doc under a CS-3 PENDING_APPLY RESERVATION-hold — tracked
        // explicitly in `held_reservation_lnd` (set when an online wire op holds; re-derived from the
        // real `delivery_reservation` table on a fault re-sync). This is NARROWER than "a Sending doc
        // under STOP_MODE": a drain / crash transport failure can commit a doc SENDING + halt the node
        // WITHOUT a CS-3 reservation (verified — real `operator_complete` returns "no held reservation
        // rests" there), and such a doc is NOT operator-completable. Absent ⇒ inert no-op → Refused.
        let Some((held_lnd, online_origin, held_doc_type, held_session_end)) =
            self.held_reservation
        else {
            return ExpectedOutcome::Release(None);
        };
        // Across a shift boundary there is no offline "not accepted" (operator's decision 3):
        // refused before any mutation while the register has a detached shift.
        let across_shifts =
            matches!(kind, OperatorResolutionKind::NotAcceptedOffline) && !self.detached.is_empty();
        // The held END of the session being delivered is settled only by its delivery: prod refuses
        // "not accepted" before any mutation (`NotAcceptedOverSessionEnd`) — hold intact.
        if across_shifts
            || (held_session_end && matches!(kind, OperatorResolutionKind::NotAccepted))
        {
            return ExpectedOutcome::Release(None);
        }
        // Active offline session — the FULL prod predicate (`complete_operator_pending` selects
        // GOING_ONLINE iff a session rests OPENING / OPEN / DRAINING). `is_some()` is NOT it:
        // `adopt_fault_deferred` re-reads the LATEST session row whatever its state, so after a
        // Reboot that follows a finished drain the model holds `Some(Closed)` — and predicted
        // GOING_ONLINE where prod, correctly, went ONLINE (fuzzer catch, seed `28b0593e…` in
        // `invariant_fuzzer.regressions`: OnlineSell, GoOnline, OnlineSell(Superseded), Reboot,
        // OperatorComplete(Accepted)).
        let has_active_offline_session = matches!(
            self.session,
            Some(
                OfflineSessionState::Opening
                    | OfflineSessionState::Open
                    | OfflineSessionState::Draining
            )
        );
        let origin_blocked = self.mode == NodeMode::Blocked;
        let Some(witness) = released_witness(
            kind,
            online_origin,
            has_active_offline_session,
            origin_blocked,
        ) else {
            // Origin cross-check contradiction: prod fail-closes BEFORE any mutation — hold intact.
            return ExpectedOutcome::Release(None);
        };
        // bd PRRO_GATE-k3y — the §3.4 operator SHIFT edge, applied by
        // `operator_completion::complete_operator_resolution` in the SAME tx as the core. Before
        // that ticket the admin CLI called the core directly, so prod moved no shift state and this
        // model matched a BYPASS; the model is the reason the regression would have stayed
        // invisible. Computed here (no mutation yet) because prod applies it FIRST — a projection
        // refusal rolls the whole completion back, hold intact.
        let shift_after = match operator_shift_edge(held_doc_type, online_origin, kind) {
            // `MacReseedOnShiftFamily`: §3.4 has no cell for a chain-seed correction on a
            // shift-family document. Prod errors out before touching anything.
            ShiftEdge::Refused => return ExpectedOutcome::Release(None),
            ShiftEdge::Move(from, to) => {
                // An OFFLINE `NotAcceptedOffline` on a shift the drain's stop sent to manual
                // reconciliation takes the edge from the state the shift had BEFORE the stop, by
                // the resume's own derivation (`delivery_resume::return_held_documents_shift`);
                // not derivable → refused whole.
                let at = if matches!(kind, OperatorResolutionKind::NotAcceptedOffline)
                    && self.shift_state == ShiftState::RequiresManualReconciliation
                {
                    self.state_before_the_stop()
                } else {
                    Some(self.shift_state)
                };
                if at != Some(from) {
                    // Prod's `HeldShiftRefused` / the `apply_shift_transition` CAS returning
                    // non-`Applied` → the whole `BEGIN IMMEDIATE` rolls back.
                    return ExpectedOutcome::Release(None);
                }
                Some(to)
            }
            ShiftEdge::NoEdge => None,
        };
        // bd PRRO_GATE-2nk (§5a) — OFFLINE-origin `NotAcceptedOffline` RELEASE: the gap-4b cohort-cancel
        // + chain rewind (delivery_reservation.rs offline_cohort_cleanup). Reached only for an offline
        // hold (an online-origin NotAcceptedOffline already returned Release(None) via the witness gate).
        if matches!(kind, OperatorResolutionKind::NotAcceptedOffline) {
            // FORK GUARD (offline_cohort_cleanup): a later successor that is neither a cancellable
            // OFFLINE_LOCAL_ACK nor already dead (CANCELLED/ABORTED) → prod REFUSES, mutating nothing.
            // One-session approximation ("all later lnds" ≈ same session) is safe for this alphabet
            // (a halted offline hold admits no online-origin successor); a multi-session breach would RED.
            let later_fork = self.docs.range((held_lnd + 1)..).any(|(_, st)| {
                !matches!(
                    st,
                    DocState::OfflineLocalAck | DocState::Cancelled | DocState::Aborted
                )
            });
            if later_fork {
                return ExpectedOutcome::Release(None);
            }
            let cancel: Vec<i64> = self
                .docs
                .range((held_lnd + 1)..)
                .filter(|(_, st)| **st == DocState::OfflineLocalAck)
                .map(|(l, _)| *l)
                .collect();
            for l in cancel {
                // bd PRRO_GATE-x5o: a CANCELLED doc leaves the turnover set, so its cash leg stops
                // counting — under bd PRRO_GATE-6hl that needs no reversal call: `cash_on_hand()`
                // re-asks `counted_in_turnover` about the doc's CURRENT state on the next read.
                self.docs.insert(l, DocState::Cancelled);
            }
            // spec §8.1 — rewind to the held doc's OWN immutable chain link, the same column prod
            // reads back.  This used to be `self.seed = None`, a structural marker whose exact
            // value `run_harness` then checked relationally against the ledger; see `doc_prev` for
            // why a marker stops being good enough once the tip has to be COMPARED.
            //
            // Absent from the map ⇒ the model never saw this document minted (it was adopted across
            // a fault window, and `adopt_fault_deferred` re-derives every link precisely so this
            // cannot happen).  Falling back to genesis rather than panicking is deliberate: the
            // harness's phase-C tip assertion names the drift far more precisely than a panic here
            // would, and it names it at the op that caused it.
            self.seed = self.doc_prev.get(&held_lnd).copied().flatten();

            // The held doc escalates to RMR, which is ALSO outside the turnover set — again
            // nothing to reverse by hand (the leg x5o had to remember, 6hl made structural).
            self.docs
                .insert(held_lnd, DocState::RequiresManualReconciliation);
            self.ruled_out_lnds.insert(held_lnd);
            self.mode = node_mode_from_str(witness.node_mode); // GOING_ONLINE (active session drains)
                                                               // k3y: an OFFLINE shift-family `NotAcceptedOffline` also rolls the OLPD/CLPD edge back.
            if let Some(to) = shift_after {
                self.shift_state = to;
                self.drain_stop_from = None;
            }
            // wcq: the cancelled cohort can contain the shift's own anchor document.
            self.escalate_orphaned_pending_drain_shift();
            self.close_a_shift_never_opened();
            // The same post-step as after `Accepted` (`admin::resolve_operator_pending_by` (4)).
            self.resume_delivery_after_ruling();
            return ExpectedOutcome::Release(Some(witness));
        }
        // Release: transition the held doc, un-halt the node, advance the seed for the seed-movers.
        let new_doc_state = match kind {
            OperatorResolutionKind::Accepted => DocState::Sent,
            _ => DocState::RequiresManualReconciliation,
        };
        self.docs.insert(held_lnd, new_doc_state);
        // An ONLINE "not accepted" marks the document too (`delivery_reservation.rs`
        // `mark_ruled_out`); the chain does not move by it. `MacReseed` leaves no mark.
        if matches!(kind, OperatorResolutionKind::NotAccepted) {
            self.ruled_out_lnds.insert(held_lnd);
        }
        self.mode = node_mode_from_str(witness.node_mode);
        // k3y: the §3.4 shift edge commits with the rest of the completion (ONE tx).
        if let Some(to) = shift_after {
            // Cross-shift carry: prod's `apply_shift_transition` persists the closing drawer on a
            // close by a closing document (edge 10 `Closing → Closed` here: the held Z ruled
            // Accepted), keyed on the edge — `self.shift_state` is still `from` (CAS-checked above).
            if matches!(
                (self.shift_state, to),
                (ShiftState::Closing, ShiftState::Closed)
                    | (ShiftState::ClosingLocalPendingDrain, ShiftState::Closed)
            ) {
                self.carry_cash_kop = self.cash_on_hand();
            }
            self.shift_state = to;
        }
        // wcq: prod runs the orphan check after EVERY completed ruling, not only the rollback.
        self.escalate_orphaned_pending_drain_shift();
        // frt: after an `Accepted` ruling prod's post-step resumes delivery (the shift back to its
        // state before a drain's stop); with nothing to resume it is a quiet no-op. The session's
        // END ruled accepted rests `SENT` and the next drain finalizes over it; ruled "not
        // accepted" it is over like a refused one, another is made, and delivery resumes the same
        // way (bd `PRRO_GATE-m76n`, `PRRO_GATE-pp16`). A "not accepted" of any other online
        // document resumes nothing.
        let over_the_end = held_doc_type == DocType::OfflineSessionEnd;
        match kind {
            OperatorResolutionKind::Accepted => {
                self.session_has_end |= over_the_end;
                self.resume_delivery_after_ruling();
            }
            OperatorResolutionKind::NotAccepted if over_the_end => {
                self.end_refused = true;
                self.resume_delivery_after_ruling();
            }
            _ => {}
        }
        // Seed advance mirrors prod completion: Accepted advances ONLY for an ONLINE-origin doc
        // (delivery_reservation.rs:1374 `if online`) — an OFFLINE-origin doc already advanced the
        // seed at issuance, so its Accepted completion leaves the tip untouched.  MacReseed is
        // ONLINE-only and re-bases the tip.  The differential seed check is STRUCTURAL (advanced iff
        // the model advanced), so the exact value only needs to CHANGE from the pre-completion tip.
        let advances_seed = match kind {
            OperatorResolutionKind::Accepted => online_origin,
            OperatorResolutionKind::MacReseed => true,
            OperatorResolutionKind::NotAccepted | OperatorResolutionKind::NotAcceptedOffline => {
                false
            }
        };
        if advances_seed {
            self.seed = Some(synth_unsigned_hash(held_lnd));
        }
        // The hold is discharged (`held_reservation` is re-synced from reality by the harness after
        // this op — the fence is now clear, so a subsequent op can hold anew).
        ExpectedOutcome::Release(Some(witness))
    }

    /// bd `PRRO_GATE-hpc` — predict a T=112 replenish.
    ///
    /// `Granted`: prod inserts the granted codes (`INSERT OR IGNORE`) and advances the chain seed to
    /// `sha256(request_xml)` — a value the model CANNOT compute (it builds no XML), so the advance is
    /// recorded STRUCTURALLY, exactly as the `NotAcceptedOffline` rewind marker is.  The synthetic
    /// value is keyed off a NEGATIVE ordinal so it can never collide with a document hash
    /// (`synth_unsigned_hash(lnd)` for a real doc always uses a non-negative `lnd`).
    ///
    /// **`next_lnd` deliberately does NOT move** — that is what makes the witness's `lnd_at_write`
    /// ordering frame meaningful, and what the after-SELL tie-break in
    /// `active_chain_tip_unsigned_xml_sha256` depends on.
    ///
    /// `ServerReject`: prod persists NOTHING — no codes, no seed advance, no witness.
    /// bd `PRRO_GATE-knk` — prod's PRE-WIRE refusal predicate, mirrored as its own method so the
    /// ordering against the post-wire fence stays greppable (see `apply_replenish`).
    ///
    /// Mirrors prod's FULL disjunction rather than the obvious state: it counts
    /// `offline_fiscal_no IS NOT NULL AND state IN ('OFFLINE_LOCAL_ACK','ERROR_RETRYABLE')` —
    /// `ErrorRetryable` is in because such a doc already crossed `OFFLINE_LOCAL_ACK` and still has
    /// no DPS acceptance. Gating both arms on `offline_origin_lnds` mirrors the
    /// `offline_fiscal_no IS NOT NULL` clause, so an ONLINE-origin `ErrorRetryable` (which never
    /// advanced the seed — A.3 advances at the `Sending → Sent` CAS) does NOT block, exactly as in
    /// production.
    fn undrained_offline_backlog(&self) -> bool {
        self.docs.iter().any(|(lnd, st)| {
            self.offline_origin_lnds.contains(lnd)
                && matches!(st, DocState::OfflineLocalAck | DocState::ErrorRetryable)
        })
    }

    fn apply_replenish(&mut self, leaf: ReplenishLeaf) -> ExpectedOutcome {
        // S7-2 fence (FOUND GENERATIVELY, 2026-07-31): prod refuses a replenish outright while the FN
        // has an ACTIVE delivery reservation — `offline_code_replenish.rs` calls
        // `delivery_reservation::fn_fence_active_tx` INSIDE the envelope and bails with
        // "replenish refused: FN … has an active delivery reservation (S7-2 fence)" before touching
        // the code pool or the seed. The T=112 seed advance would otherwise race a delivery that is
        // mid-flight on the same chain. The model must predict that refusal or the differential
        // diverges the moment the generator lands a Replenish after a held-producing op.
        //
        // The gate is `fence_active`, NOT `held_reservation.is_some()`. That distinction was found the
        // hard way: the first cut gated on the hold, and the 4096 capstone shrank a failure to
        // `[Crash(Send), Replenish(Granted)]` — a crash at Send leaves `CALL_STARTED` residue, which
        // raises prod's fence but produces NO completable hold, so the model predicted `granted` while
        // prod refused. Adjudicated PROD = CORRECT (the seed must not move while a delivery outcome is
        // unknown); the model was widened to prod's own predicate. That seed is pinned in
        // `invariant_fuzzer.regressions` and in the directed tooth
        // `replenish_refused_after_crash_at_send`.
        // ORDER MIRRORS PROD, and phase D proved that the order is observable.
        //
        // The backlog check sits BEFORE the wire (`offline_code_replenish.rs:245`) and the fence
        // check sits INSIDE the persist envelope, i.e. AFTER it (`:402-411`). Both refuse, but only
        // one of them refuses before DPS has seen anything — so with both conditions true, prod
        // never reaches the wire and the peer cannot have moved. The model used to check the fence
        // first and, worse, treated both as if nothing had left the building; the capstone caught it
        // the first time the ambiguous leaf was generated (`Replenish(Ambiguous)`: model said
        // `Doc(1)`, the harness peer was on a non-doc tip).
        if self.undrained_offline_backlog() {
            return ExpectedOutcome::Replenish { granted: false };
        }
        if self.fence_active {
            // POST-WIRE no longer: bd `PRRO_GATE-2fr` moved this check ahead of the wire, so the
            // request never leaves the building and DPS cannot re-base on it. Before that fix this
            // arm had to move the peer — the fuzzer is what found the ordering, and the model
            // mirroring prod's ordering is what turned an internal disagreement into the finding.
            return ExpectedOutcome::Replenish { granted: false };
        }
        // 2026-12-21 — an OUTSTANDING ambiguity (an earlier `AmbiguousUnasked`) is settled FIRST,
        // before the request is built (production's step 2c, `clear_locked`), mirroring its rule:
        // a document accepted since lifts it; the seed moved since, or a peer whose latest check is
        // no longer that request → refused `CODES_REQUEST_PENDING_CLEAR`, nothing sent, nothing
        // moved; else the request was processed → the seed advances to it (no codes), then the
        // leaf plays on that seed.
        if let Some(pending) = self.pending_t112 {
            if self.newest_accepted_lnd() > pending.accepted_lnd
                || self.seed == Some(pending.request)
            {
                // Lifted by an accepted document, or the seed already is the request's hash
                // (`already_there`): over, nothing moves.
                self.pending_t112 = None;
            } else if self.seed != pending.built_on || !pending.peer_latest_is_request {
                return ExpectedOutcome::Replenish { granted: false };
            } else {
                self.seed = Some(pending.request);
                self.pending_t112 = None;
            }
        }
        // bd `PRRO_GATE-h7b` — DPS chain-checks the T=112 request, so a leaf is an INTENT, not a
        // fact. On a `<MAC>` it has never accepted it answers `-12` and its tip does not move (live
        // probe, 2026-08-01); on a STALE-but-seen one it accepts and re-bases (the [N=1] H2
        // capture). Keyed on SEEN for exactly that reason — "diverged" would collapse the two.
        let tip_is_foreign = self
            .seed
            .is_some_and(|seed| !self.peer_seen.contains(&seed));
        if tip_is_foreign
            && matches!(
                leaf,
                ReplenishLeaf::Granted | ReplenishLeaf::Ambiguous | ReplenishLeaf::AmbiguousUnasked
            )
        {
            return ExpectedOutcome::Replenish { granted: false };
        }
        match leaf {
            ReplenishLeaf::Granted => {
                self.codes_issued += 1;
                self.seed = Some(synth_unsigned_hash(-self.codes_issued - 1));
                // spec §4 row 13 — a GRANTED T=112 is a CONVERGENCE, not an issuance: DPS re-bases
                // on the request it just processed, so BOTH tips land on `sha256(request_xml)`.
                // The model cannot compute that value any more than it can compute a document
                // hash, so the convergence is recorded the only honest way — one fresh symbol
                // assigned to both sides.  (Row 13a, the undrained-backlog divergence, cannot be
                // reached from here: prod refuses that replenish outright — bd `PRRO_GATE-knk`.)
                if let Some(fresh) = self.seed {
                    self.peer_accepts(fresh);
                }
                ExpectedOutcome::Replenish { granted: true }
            }
            ReplenishLeaf::ServerReject => ExpectedOutcome::Replenish { granted: false },
            // PHASE D (spec §4 row 13b, bd PRRO_GATE-2ds) — the reply was lost AFTER DPS processed
            // the request. OUR side is a refusal in every observable way: the persist happens in the
            // same envelope as the reply, so nothing lands — no code, no seed advance, no witness.
            // The peer, though, re-based onto the request it did process.
            //
            // The model states that with a fresh NON-DOCUMENT symbol, mirroring how it handles the
            // granted convergence: it can no more compute `sha256(request_xml)` than a document
            // hash, and inventing agreement would be worse than naming the divergence. The symbol
            // comes from a namespace of its own (`AMBIGUOUS_T112_BASE`), so it can never collide
            // with a granted replenish's — see `ambiguous_t112_count` for why reusing that counter
            // is a trap.
            //
            // 2026-12-21 — and the same call now ASKS: the simulated tax service's latest check is
            // the request, so production advances the seed to its hash with its witness — a
            // granted request without codes. Both sides land on the one fresh symbol; no fork.
            ReplenishLeaf::Ambiguous => {
                self.ambiguous_t112_count += 1;
                let request = synth_unsigned_hash(AMBIGUOUS_T112_BASE - self.ambiguous_t112_count);
                self.peer_accepts(request);
                self.seed = Some(request);
                ExpectedOutcome::Replenish { granted: false }
            }
            // The former `Ambiguous`: the question after the lost answer got no answer either —
            // nothing on our side, the peer re-based, and the ambiguity is OUTSTANDING.
            ReplenishLeaf::AmbiguousUnasked => {
                let built_on = self.seed;
                let accepted_lnd = self.newest_accepted_lnd();
                self.ambiguous_t112_count += 1;
                let request = synth_unsigned_hash(AMBIGUOUS_T112_BASE - self.ambiguous_t112_count);
                self.peer_accepts(request);
                self.pending_t112 = Some(PendingT112 {
                    built_on,
                    request,
                    accepted_lnd,
                    peer_latest_is_request: true,
                });
                ExpectedOutcome::Replenish { granted: false }
            }
        }
    }

    /// 2026-12-22 — does `op`'s request, the time gate passed, reach the write path's step that
    /// settles a lost code-request answer before an online document (`inline::run_staged`: after
    /// the pre-mint gates, before `stage_acquire`)? The guards of the acquire (the shift, the
    /// drawer, a sibling, a replay) come after it; what comes before it is the interpreter's own
    /// refusal of an op off its lane, the conversion's, and the Z's dispatch.
    /// `SellWithClosedShift` forces its state first and settles in its own arm.
    fn reaches_the_document_step(&self, op: &Op) -> bool {
        match op {
            Op::OnlineSell(_)
            | Op::OfflineSell
            | Op::OnlineReturn(_)
            | Op::OfflineReturn
            | Op::OnlineServiceIn(_)
            | Op::OnlineServiceOut(_)
            | Op::OnlineEpz(_)
            | Op::OnlineShiftOpen(_)
            | Op::L5Probe(L5Kind::Valid) => true,
            Op::PaidSell(_) | Op::PaidReturn(_) | Op::Rounded(..) => {
                paid_refusal(op, self.drawer_as_read()).is_none()
            }
            Op::OnlineZReport(_) => self.z_dispatch_passes(),
            Op::DuplicateIdemKey => match self.time.replay_doc {
                Some(DocType::ZReport | DocType::ShiftClose) => self.z_dispatch_passes(),
                Some(_) => true,
                None => false,
            },
            _ => false,
        }
    }

    /// Does the Z's dispatch let a Z through to the staged lane (`inline::run_z_dispatch`): a
    /// shift to close (one closed already, offline too, is answered before the gate), not in manual
    /// reconciliation (a senior's Z releases it — `ZBy`'s own), and quiescent?
    fn z_dispatch_passes(&self) -> bool {
        self.current_shift_known
            && !matches!(
                self.shift_state,
                ShiftState::Closed
                    | ShiftState::ClosingLocalPendingDrain
                    | ShiftState::RequiresManualReconciliation
            )
            && !self.has_z_quiescence_blocker()
    }

    /// 2026-12-22 — production's `offline_code_replenish::settle_before_document`: an outstanding
    /// ambiguity of a register trading ONLINE is settled before the document is signed. Lifted by
    /// a document accepted since → nothing written; an undelivered offline backlog or a delivery
    /// in flight → not asked; the seed already the request's → over, nothing moves; the peer's
    /// latest check is the request → the seed advances to it; anything else → still outstanding.
    /// (`not_processed` needs the gap to pass, which no run lives long enough for.) The document
    /// goes on whatever happened here.
    fn settle_before_online_document(&mut self) {
        let Some(pending) = self.pending_t112 else {
            return;
        };
        if self.mode != NodeMode::Online {
            return;
        }
        if self.newest_accepted_lnd() > pending.accepted_lnd {
            self.pending_t112 = None;
            return;
        }
        if self.undrained_offline_backlog() || self.fence_active {
            return;
        }
        let already_there = self.seed == Some(pending.request);
        if already_there || (self.seed == pending.built_on && pending.peer_latest_is_request) {
            self.seed = Some(pending.request);
            self.pending_t112 = None;
            self.settled_before_document = Some(pending.request);
        }
    }

    /// The newest document the tax service has accepted (`SENT` … `ACK`) — production's
    /// `offline_code_replenish::newest_accepted_lnd`, over the model's own documents.
    fn newest_accepted_lnd(&self) -> Option<i64> {
        self.docs
            .iter()
            .filter(|(_, st)| {
                matches!(
                    st,
                    DocState::Sent | DocState::Kvt1 | DocState::Kvt2 | DocState::Ack
                )
            })
            .map(|(lnd, _)| *lnd)
            .max()
    }

    /// L6 — X-report (поточний звіт): a pure read.  ALWAYS `NoMutation` — the
    /// snapshot never allocates an lnd, advances the seed, consumes a code, mints
    /// a doc/inbox row, or transitions the shift.  The turnover-snapshot equality
    /// (`self.cash_on_hand()`) is checked by the harness against the real
    /// `XReportPayload.cash_on_hand_kop`; the model itself does not mutate.
    fn apply_x_report(&self) -> ExpectedOutcome {
        ExpectedOutcome::NoMutation
    }

    /// Does an X report asked for now answer (`None`), or which code refuses it? It reads the open
    /// shift and nothing else: neither the node's mode, nor an age, nor a receipt that still waits
    /// for its confirmation stands in its way.
    ///
    /// Two answers are kept as production gives them, on purpose:
    /// - over a shift closed OFFLINE (`CLOSING_LOCAL_PENDING_DRAIN`) it answers: the shift is the
    ///   register's current one until the drain delivers its Z, and its sums are read from it;
    /// - over a shift in manual reconciliation (and in error) it is refused `NO_OPEN_SHIFT`, not
    ///   the shift's own code: production reads "no shift this report can speak of".
    pub fn x_report_refusal(&self) -> Option<&'static str> {
        let answers = matches!(
            self.shift_state,
            ShiftState::Opening
                | ShiftState::Opened
                | ShiftState::OpenedLocalPendingDrain
                | ShiftState::Closing
                | ShiftState::ClosingLocalPendingDrain
        );
        (!answers || !self.current_shift_known).then_some("NO_OPEN_SHIFT")
    }

    /// A POST-SIGN refusal: reality reaches `SIGNED` (the lnd IS allocated), then
    /// a dispatcher / offline-ack refusal aborts it → a non-issued `Aborted` row
    /// (mirrors the prod `terminalise_inbox` seam, migration 025).  Like the
    /// online-reject non-issued row, the lnd is consumed (`next_lnd` advances) but
    /// the seed does NOT advance and no code is consumed.  Classified `NoMutation`
    /// (no issuance) — a row exists but no receipt was issued.
    fn mint_aborted_refusal(&mut self) -> ExpectedOutcome {
        let lnd = self.next_lnd;
        self.mint_doc(lnd, DocState::Aborted, self.seed);
        self.next_lnd += 1;
        ExpectedOutcome::NoIssuanceRow
    }

    /// O2 — predict a SELL that COMPLETED under a crash.  An Offline-node
    /// `Crash(Send)` / `Crash(Kvt1)` never reaches the wire (the offline-ack path
    /// makes no wire call), so `inline::run` COMPLETES as a real offline sell
    /// (`RealOutcome::Doc`).  That outcome is DETERMINISTIC — reuse the plain
    /// offline-sell prediction (`OFFLINE_LOCAL_ACK` consuming a code, or
    /// `mint_aborted_refusal` when no code / no session).  Computed purely from
    /// `self.next_lnd` / `self.seed` / codes — **DB-READ-INDEPENDENT**, so routing
    /// it through the `PredictableMutating` differential is NOT vacuous (pre-O2:
    /// `Op::Crash → ExpectedOutcome::Fault` → `check_differential` `Ok(())`
    /// unconditional → the real DB was adopted blindly).  The genuinely-
    /// nondeterministic crash recoveries (wire-reached `Crashed`, MAC-recovery)
    /// stay `Fault`; this is the ONE narrow predictable slice (spec §9 / U2/O2).
    pub fn predict_crash_completed_sell(&mut self) -> ExpectedOutcome {
        // PRRO_GATE-91b — the completed sell passed the time gate first.
        self.time.refusal = None;
        self.settled_before_document = None;
        if self.judge_time(DocType::Sell).is_some() {
            return ExpectedOutcome::NoMutation;
        }
        self.apply_sell(&DpsScript(Vec::new()), false)
    }

    /// A.3 PR-C — does a NON-ISSUED sibling rest on the FN (the D5-gate blocker
    /// predicate, mirrored)?  Blocks: any doc in a non-terminal in-flight state
    /// {`PREPARED`,`SIGNED`,`ENCRYPTED`,`SENDING`} (always non-issued — ofn/sfn
    /// unset) OR an ONLINE-origin `ERROR_RETRYABLE` (non-issued; an offline-origin
    /// ER is issued and does NOT block).  Mirrors the prod
    /// `exists_blocking_non_issued_sibling_tx` predicate (state IN the 5 in-flight
    /// states AND NOT `is_issued`).  At a fresh mint the new doc is youngest, so
    /// any blocker (all have `lnd < next_lnd`) gates it — no lnd-ordering needed.
    fn has_write_gate_blocker(&self) -> bool {
        self.docs.iter().any(|(lnd, st)| {
            matches!(
                st,
                DocState::Prepared | DocState::Signed | DocState::Encrypted | DocState::Sending
            ) || (*st == DocState::ErrorRetryable && !self.offline_origin_lnds.contains(lnd))
        })
    }

    /// The first lnd of the register's CURRENT shift, as the model reads `shift_id = current
    /// shift`: the current shift began at the latest SHIFT_OPEN (read the same way in
    /// `escalate_orphaned_pending_drain_shift`); with none, the fixture's seeded shift is current
    /// and every document is its own.
    fn current_shift_from(&self) -> i64 {
        self.shift_open_lnds
            .iter()
            .next_back()
            .copied()
            .unwrap_or(i64::MIN)
    }

    /// THE Z-quiescence set, of an online and an offline Z alike: production's
    /// `fiscal_documents::list_shift_pending_receipts_for_z_quiescence` over the CURRENT shift, in
    /// lnd order, every clause mirrored:
    /// - the shift: `shift_id` = the node's current shift ([`Self::current_shift_from`]) — an
    ///   unconfirmed sale of an EARLIER shift holds no Z of this one (fuzzer find 2026-12-13, seed
    ///   `cc e90495b2…`: a Z reports its own shift);
    /// - the doc type: SELL / RETURN / SERVICE_IN / SERVICE_OUT / CASH_ADVANCE_EPZ — every
    ///   document of the alphabet that is neither a shift-lifecycle document nor a session
    ///   boundary (fuzzer find 2026-12-28, seed `cc 1d668484…`: the END of a delivered session
    ///   resting `SENT` held the model's online Z, not production's);
    /// - the state: PREPARED / SIGNED / ENCRYPTED / SENDING / SENT / KVT1 / KVT2 /
    ///   ERROR_RETRYABLE, OR manual reconciliation of a document that got a server number, online or
    ///   offline, and that nobody ruled out (`UNDECIDED_WITH_NUMBER_SQL`).
    ///
    /// No production constant carries the set (it is a SQL literal); this is the model's own fork
    /// of it, like `MODEL_OFFLINE_ISSUED_STATES`.
    pub fn z_quiescence_pending(&self) -> Vec<(i64, DocState)> {
        self.docs
            .range(self.current_shift_from()..)
            .filter(|(lnd, _)| {
                !self.shift_lifecycle_lnds.contains(lnd) && !self.boundary_lnds.contains(lnd)
            })
            .filter(|(lnd, st)| {
                matches!(
                    st,
                    DocState::Prepared
                        | DocState::Signed
                        | DocState::Encrypted
                        | DocState::Sending
                        | DocState::Sent
                        | DocState::Kvt1
                        | DocState::Kvt2
                        | DocState::ErrorRetryable
                ) || (**st == DocState::RequiresManualReconciliation
                    && !self.ruled_out_lnds.contains(lnd)
                    && self.numbered_lnds.contains(lnd))
            })
            .map(|(lnd, st)| (*lnd, *st))
            .collect()
    }

    /// The gate's strict pass (`z_builder::quiesce_shift_before_z`) over that set: the leading
    /// contiguous KVT2 run, which it finalizes to ACK first, and what still pends after it.
    pub fn z_strict_pass(&self) -> (Vec<i64>, Vec<(i64, DocState)>) {
        let mut finalized = self.z_quiescence_pending();
        let leading = finalized
            .iter()
            .take_while(|(_, st)| *st == DocState::Kvt2)
            .count();
        let rest = finalized.split_off(leading);
        (finalized.into_iter().map(|(lnd, _)| lnd).collect(), rest)
    }

    /// Production's `z_builder::z_gate` over what is still pending after its strict pass (bd
    /// `PRRO_GATE-tqmr`), every clause mirrored: the node OFFLINE, or ONLINE with the shift over
    /// 24 h (`Budgets::shift_over_24h`, whatever the lifted limits — `None`: a shift without a
    /// SHIFT_OPEN has no age); and EVERY document pending of the kind
    /// `fiscal_documents::awaits_only_confirmation` names — born online, numbered by the tax
    /// service, `SENT` / `KVT1` / `KVT2`. The gate's other kind, the resting hold an OFFLINE register
    /// sells over, has no clause: no lane of this model leaves a hold on an OFFLINE register
    /// (the model's fence); the link lane reaches it (`lane::REACH`, "a Z over a held receipt").
    pub fn z_goes_over(&self, rest: &[(i64, DocState)]) -> bool {
        (self.mode == NodeMode::Offline
            || self.mode == NodeMode::Online
                && self
                    .time
                    .shift_seconds()
                    .is_some_and(|s| s >= crate::time_model::SHIFT_LIMIT_SECONDS))
            && rest.iter().all(|(lnd, st)| {
                matches!(st, DocState::Sent | DocState::Kvt1 | DocState::Kvt2)
                    && !self.offline_origin_lnds.contains(lnd)
                    && self.numbered_lnds.contains(lnd)
            })
    }

    /// Does the gate hold a Z asked for now (`Z_QUIESCENCE_PENDING`)? Something still pends after
    /// the strict pass, and the Z is not let through over it.
    pub fn has_z_quiescence_blocker(&self) -> bool {
        let (_, rest) = self.z_strict_pass();
        !rest.is_empty() && !self.z_goes_over(&rest)
    }

    /// A RETURN — chain-wise IDENTICAL to a SELL at the model level for lnd/seed/
    /// codes.  The fuzzer enters at `inline::run`, downstream of `convert.rs`, so
    /// INV-21 does NOT refuse here.  The derived drawer (`cash_on_hand()`) tracks
    /// what prod actually does (may go negative on empty-drawer returns); the
    /// `check_cash_on_hand` oracle detects divergence independently.
    /// Routes through `apply_sell` with `is_return=true` for the SSOT cash delta.
    fn apply_return(&mut self, script: &DpsScript) -> ExpectedOutcome {
        self.apply_sell(script, true)
    }

    /// L3 — Online service cash-in (`is_out=false`) or cash-out (`is_out=true`).
    ///
    /// **Wire semantics:** online-only; same lnd/seed bookkeeping as the online arm
    /// of `apply_sell` (D5 gate, advance-at-SEND, Rejected→NoIssuanceRow, etc.).
    ///
    /// **Cash accounting:** counted at ACK (mirrors `aggregate_shift_cash` which
    /// filters `state IN ('ACK','OFFLINE_LOCAL_ACK')`):
    ///   ServiceIn  → `cash_on_hand += CASH_AMOUNT_KOP`
    ///   ServiceOut → `cash_on_hand -= CASH_AMOUNT_KOP`
    ///
    /// **Guard-3b (INV-21):** ServiceOut is refused fail-closed PRE-MINT (NoMutation)
    /// when `cash_on_hand < CASH_AMOUNT_KOP`.  Mirrors the in-lease check added in
    /// `stage_acquire` for ServiceOut (online-only; the fuzzer enters at
    /// `inline::run` downstream of `convert.rs`, so only the in-lease arm is
    /// in-lane here).
    fn apply_service_io(&mut self, script: &DpsScript, is_out: bool) -> ExpectedOutcome {
        // Service-io is online-only in production.
        if self.mode != NodeMode::Online {
            return ExpectedOutcome::NoMutation;
        }
        if !self.shift_is_open() {
            return ExpectedOutcome::NoMutation;
        }
        // Guard-3b (in-lease): ServiceOut refused pre-mint when drawer insufficient.
        if is_out && self.cash_on_hand() < CASH_AMOUNT_KOP {
            return ExpectedOutcome::NoMutation;
        }
        // D5 gate: refused pre-mint while a non-issued sibling rests.
        if self.has_write_gate_blocker() {
            return ExpectedOutcome::NoMutation;
        }
        // `-12` is NOT fault-class — see the note on the same leaf in `apply_sell`:
        // S7-1 R3 retired the auto re-sign, so the shared HELD path below predicts
        // it exactly (doc rests `Sending`, node STOP_MODE, seed unmoved).
        let lnd = self.next_lnd;
        let previous_hash = self.seed;
        let unsigned_hash = synth_unsigned_hash(lnd);
        let doc_state = online_outcome_state(script);
        // spec §4 rows 1-4 — and what the SAME send did to the peer (see `PeerEffect`).
        self.move_peer_for_online_send(script, unsigned_hash);
        if doc_state == DocState::Sending {
            // CS-3 S7-1: a HELD online outcome (ambiguous / Superseded / transient after
            // CALL_STARTED) flips the node to STOP_MODE — record_outcome's early node-safety halt.
            self.mode = NodeMode::StopMode;
        }
        self.mint_doc(lnd, doc_state, previous_hash);
        self.next_lnd += 1;
        // bd PRRO_GATE-a6n — cash from the ISSUANCE boundary, not from ACK: prod's
        // `aggregate_shift_service_io` selects `counted_in_turnover`, which for the online
        // lane counts from the `Sending → Sent` CAS (sfn stamped).  bd PRRO_GATE-6hl — the
        // leg is recorded AT MINT whatever the landing state, exactly as prod stores the
        // `amount_kop` payload at mint; `cash_on_hand()` asks the predicate.  That is what
        // lets a later `Sending → Sent` operator completion bring this leg INTO the drawer
        // without a hook here.
        if is_out {
            self.record_cash(lnd, -CASH_AMOUNT_KOP);
        } else {
            self.record_cash(lnd, CASH_AMOUNT_KOP);
        }
        if Self::online_origin_advances_seed(doc_state) {
            self.seed = Some(unsigned_hash);
        }
        if doc_state == DocState::Rejected {
            return ExpectedOutcome::NoIssuanceRow;
        }
        ExpectedOutcome::Mutated(Mutation {
            lnd,
            doc_state,
            seed_after: self.seed,
            previous_hash,
            code_consumed: self.code_consumed_observable(),
            shift_state_after: None,
        })
    }

    /// L3 — Offline service cash-in/out.  Mirrors `OfflineSell`/`OfflineReturn`:
    /// local issuance (OFFLINE_LOCAL_ACK + code consumed + seed advance), no wire.
    ///
    /// **Guard-3b:** the in-lease guard is ONLINE-ONLY (`stage_acquire` scopes
    /// the check to `Channel::Online`).  Offline ServiceOut only has the
    /// pre-inbox L1 guard (convert.rs), which is downstream of `inline::run`.
    /// We do not model the L1 refusal here — the fuzzer fixture ensures
    /// sufficient cash via prior `OfflineServiceIn` (or starts with enough).
    ///
    /// **Cash accounting:** counted at OLA, same as offline SELL/RETURN.
    fn apply_offline_service_io(&mut self, is_out: bool) -> ExpectedOutcome {
        // Offline lane requires Offline mode + open offline session.
        if self.mode != NodeMode::Offline {
            return ExpectedOutcome::NoMutation;
        }
        if self.session != Some(OfflineSessionState::Open) {
            return ExpectedOutcome::NoMutation;
        }
        if !self.shift_is_open() {
            return ExpectedOutcome::NoMutation;
        }

        // T2 close-reserve (`enforce_offline_close_reserve`): every document that takes an
        // offline code inside the shift is held to it (`held_to_offline_close_reserve` —
        // all but Z / SHIFT_CLOSE / BEGIN / END), service cash in / out and the
        // EPZ (which delegates here) as much as a sale.  Same predicate, same place: after
        // the mode / session / shift checks, BEFORE the lazy BEGIN — a refused document
        // mints neither.
        if self.offline_close_reserve_held() {
            return ExpectedOutcome::NoMutation;
        }

        // B10 — lazy DocType=9 BEGIN interposition, mirrored from apply_sell's
        // offline arm.  On the FIRST offline doc of a session the impl mints+OLAs
        // a BEGIN before the business doc.  The harness calls check_ledger_delta
        // when real=Recovered{b10_lazy_begin_interposed}, so the model MUST predict
        // BOTH the BEGIN and the business doc in self.docs.
        //   0 codes → NoMutation (pre-mint pool guard, no rows)
        //   1 code  → BEGIN(OLA); pool exhausted → Aborted business row (Fault)
        //   ≥2 codes → BEGIN(OLA) + ServiceIn/Out(OLA)
        if !self.session_has_begin {
            if self.codes_consumed >= self.codes_issued {
                return ExpectedOutcome::NoMutation;
            }
            self.session_has_begin = true;
            let begin_lnd = self.next_lnd;
            let begin_unsigned = synth_unsigned_hash(begin_lnd);
            self.mint_doc(begin_lnd, DocState::OfflineLocalAck, self.seed);
            self.offline_origin_lnds.insert(begin_lnd);
            self.session_from_lnd = Some(begin_lnd);
            self.next_lnd += 1;
            self.codes_consumed += 1;
            self.seed = Some(begin_unsigned);
            // fall through to the business doc (chains off BEGIN's seed)
        }

        // Business doc — after any lazy BEGIN above.
        if self.codes_consumed >= self.codes_issued {
            // Pool exhausted for the business doc → offline-ack aborts it.
            return self.mint_aborted_refusal();
        }
        let lnd = self.next_lnd;
        let previous_hash = self.seed;
        let unsigned_hash = synth_unsigned_hash(lnd);
        self.mint_doc(lnd, DocState::OfflineLocalAck, previous_hash);
        self.offline_origin_lnds.insert(lnd);
        self.next_lnd += 1;
        self.codes_consumed += 1;
        // Offline-origin advances seed at OFFLINE_LOCAL_ACK (spec § offline chain).
        self.seed = Some(unsigned_hash);
        // Cash update at OLA (mirrors aggregate_shift_cash filter
        // `state IN ('ACK','OFFLINE_LOCAL_ACK')`).
        if is_out {
            self.record_cash(lnd, -CASH_AMOUNT_KOP);
        } else {
            self.record_cash(lnd, CASH_AMOUNT_KOP);
        }
        ExpectedOutcome::Mutated(Mutation {
            lnd,
            doc_state: DocState::OfflineLocalAck,
            seed_after: self.seed,
            previous_hash,
            code_consumed: self.code_consumed_observable(),
            shift_state_after: None,
        })
    }

    /// EPZ — видача готівки за ЕПЗ (online, wire-hitting).
    ///
    /// Chain-wise IDENTICAL to the online `apply_service_io(is_out=true)` arm
    /// (same lnd/seed bookkeeping, D5 gate, advance-at-SEND, Rejected→NoIssuanceRow).
    ///
    /// **Cash accounting (`− epz_out`):** counted at ACK (mirrors
    /// `aggregate_shift_epz` which filters `state IN ('ACK','OFFLINE_LOCAL_ACK')`):
    ///   EPZ ACK → `cash_on_hand -= CASH_AMOUNT_KOP`.
    /// EPZ is a CARD payform for turnover (no cash `<M>`); the drawer decrement
    /// is a LEDGER effect only.  The model tracks only the drawer (`cash_on_hand`),
    /// so card-turnover is not separately accumulated here.
    ///
    /// **Guard-3c (INV-21):** refused fail-closed PRE-MINT (NoMutation) when
    /// `cash_on_hand < CASH_AMOUNT_KOP` — mirrors the in-lease check added in
    /// `stage_acquire` for EPZ (online-only; the fuzzer enters at `inline::run`
    /// downstream of `convert.rs`, so only the in-lease arm is in-lane here).
    fn apply_epz(&mut self, script: &DpsScript) -> ExpectedOutcome {
        // EPZ online lane is online-only.
        if self.mode != NodeMode::Online {
            return ExpectedOutcome::NoMutation;
        }
        if !self.shift_is_open() {
            return ExpectedOutcome::NoMutation;
        }
        // Guard-3c (in-lease): EPZ refused pre-mint when the drawer is insufficient.
        if self.cash_on_hand() < CASH_AMOUNT_KOP {
            return ExpectedOutcome::NoMutation;
        }
        // D5 gate: refused pre-mint while a non-issued sibling rests.
        if self.has_write_gate_blocker() {
            return ExpectedOutcome::NoMutation;
        }
        // `-12` is NOT fault-class — see the note on the same leaf in `apply_sell`:
        // S7-1 R3 retired the auto re-sign, so the shared HELD path below predicts
        // it exactly (doc rests `Sending`, node STOP_MODE, seed unmoved).
        let lnd = self.next_lnd;
        let previous_hash = self.seed;
        let unsigned_hash = synth_unsigned_hash(lnd);
        let doc_state = online_outcome_state(script);
        // spec §4 rows 1-4 — and what the SAME send did to the peer (see `PeerEffect`).
        self.move_peer_for_online_send(script, unsigned_hash);
        if doc_state == DocState::Sending {
            // CS-3 S7-1: a HELD online outcome (ambiguous / Superseded / transient after
            // CALL_STARTED) flips the node to STOP_MODE — record_outcome's early node-safety halt.
            self.mode = NodeMode::StopMode;
        }
        self.mint_doc(lnd, doc_state, previous_hash);
        self.next_lnd += 1;
        // bd PRRO_GATE-a6n — cash-OUT from the ISSUANCE boundary, not from ACK (prod's
        // `aggregate_shift_epz` selects `counted_in_turnover`).  bd PRRO_GATE-6hl — recorded
        // AT MINT regardless of landing state; the predicate decides on read.
        self.record_cash(lnd, -CASH_AMOUNT_KOP);
        if Self::online_origin_advances_seed(doc_state) {
            self.seed = Some(unsigned_hash);
        }
        if doc_state == DocState::Rejected {
            return ExpectedOutcome::NoIssuanceRow;
        }
        ExpectedOutcome::Mutated(Mutation {
            lnd,
            doc_state,
            seed_after: self.seed,
            previous_hash,
            code_consumed: self.code_consumed_observable(),
            shift_state_after: None,
        })
    }

    /// EPZ — видача готівки за ЕПЗ (offline).  Mirrors `apply_offline_service_io`
    /// (is_out semantics): local issuance (OFFLINE_LOCAL_ACK + code consumed +
    /// seed advance), no wire; cash-OUT at OLA.  Guard-3c is ONLINE-ONLY in-lease
    /// (like guard-3b), so the offline lane relies on the pre-inbox guard +
    /// the durable local ledger — the fixture ensures sufficient cash.
    fn apply_offline_epz(&mut self) -> ExpectedOutcome {
        // Delegate to the offline service-io lane with is_out=true; it applies
        // the identical local-ack / code-consume / seed-advance bookkeeping and
        // subtracts CASH_AMOUNT_KOP at OLA — the same drawer decrement EPZ needs.
        self.apply_offline_service_io(true)
    }

    /// bd PRRO_GATE-wcq — the orphaned pending-drain shift rule, as `admin::resolve_operator_pending`
    /// applies it after a completed ruling (the predicate the ledger oracle calls
    /// `OrphanedPendingDrainShift`): a shift resting in `OpenedLocalPendingDrain` /
    /// `ClosingLocalPendingDrain` whose anchor documents — SHIFT_OPEN for OLPD, SHIFT_CLOSE /
    /// Z_REPORT for CLPD — are ALL dead (`ABORTED` / `REJECTED` / `CANCELLED`, or ruled out:
    /// `ruled_out_lnds`, filled by the ruling itself), or absent, can never drain out of that
    /// state and is escalated to `RequiresManualReconciliation`. A document in manual
    /// reconciliation nobody ruled out is live.
    ///
    /// "Of this shift" is read off the lnds: the current shift began at the latest SHIFT_OPEN
    /// (a pending-drain shift admits no further open), so its closing documents are the
    /// lifecycle lnds after it. A fixture shift has no SHIFT_OPEN document at all.
    fn escalate_orphaned_pending_drain_shift(&mut self) {
        let opened_at = self.shift_open_lnds.iter().next_back().copied();
        let anchors: Vec<i64> = match self.shift_state {
            ShiftState::OpenedLocalPendingDrain => opened_at.into_iter().collect(),
            ShiftState::ClosingLocalPendingDrain => self
                .shift_lifecycle_lnds
                .iter()
                .copied()
                .filter(|lnd| !self.shift_open_lnds.contains(lnd))
                .filter(|lnd| opened_at.is_none_or(|open| *lnd > open))
                .collect(),
            _ => return,
        };
        let live = anchors.iter().any(|lnd| {
            !self.ruled_out_lnds.contains(lnd)
                && self.docs.get(lnd).is_some_and(|state| {
                    !matches!(
                        state,
                        DocState::Aborted | DocState::Rejected | DocState::Cancelled
                    )
                })
        });
        if !live {
            self.shift_state = ShiftState::RequiresManualReconciliation;
            // frt: escalated by another caller than the drain's stop — its row is the newest.
            self.drain_stop_from = None;
        }
    }

    /// bd `PRRO_GATE-frt` — "resume delivery", the post-step of an `Accepted` /
    /// `NotAcceptedOffline` ruling, and of a `NotAccepted` one on the session's END
    /// (`admin::resolve_operator_pending_by` → `services::reconciliation::delivery_resume`), its
    /// rule written out in the model's own terms:
    /// D1 the shift in manual reconciliation; D2, D6, D7 [`Self::state_before_the_stop`];
    /// D3 the node `GOING_ONLINE` after the ruling; D4 nothing pending (the ruling just
    /// discharged the one hold the fence allows); D5 every document of the session `ACK`, in the
    /// drain's cohort states, or passed over by the drain — `ABORTED` / `CANCELLED` (never owed),
    /// or ruled out (in manual reconciliation, out of the chain); the session's END is not among
    /// them (an online issuance), and a ruling on it has just decided it. Then the shift returns to
    /// that state; nothing else moves.
    fn resume_delivery_after_ruling(&mut self) {
        if self.shift_state != ShiftState::RequiresManualReconciliation
            || self.mode != NodeMode::GoingOnline
        {
            return;
        }
        let deliverable = self.docs.iter().all(|(lnd, state)| {
            !self.of_the_session(*lnd)
                || if self.ruled_out_lnds.contains(lnd) {
                    *state == DocState::RequiresManualReconciliation
                } else {
                    matches!(
                        state,
                        DocState::Ack
                            | DocState::OfflineLocalAck
                            | DocState::Sent
                            | DocState::Kvt1
                            | DocState::ErrorRetryable
                            | DocState::Kvt2
                            | DocState::Aborted
                            | DocState::Cancelled
                    )
                }
        });
        if !deliverable {
            return;
        }
        // Every detached shift returns with it, or nothing does: each must have its own live
        // closing document of the session (what makes it detached, so it was closing before the
        // stop).
        let detached_return = self.detached.iter().all(|shift| {
            self.of_the_session(shift.closing_lnd)
                && !self.ruled_out_lnds.contains(&shift.closing_lnd)
                && !matches!(
                    self.docs.get(&shift.closing_lnd),
                    None | Some(DocState::Aborted | DocState::Rejected | DocState::Cancelled)
                )
        });
        if let (Some(before), true) = (self.state_before_the_stop(), detached_return) {
            self.shift_state = before;
            self.drain_stop_from = None;
            for shift in &mut self.detached {
                shift.state = ShiftState::ClosingLocalPendingDrain;
            }
        }
    }

    /// The drain's stop over a document of ANY shift of the session stops them all.
    fn stop_the_detached_shifts(&mut self) {
        for shift in &mut self.detached {
            shift.state = ShiftState::RequiresManualReconciliation;
        }
    }

    /// Is `lnd` a document of the register's latest offline session?
    fn of_the_session(&self, lnd: i64) -> bool {
        self.offline_origin_lnds.contains(&lnd)
            && self.session_from_lnd.is_some_and(|from| lnd >= from)
    }

    /// The state the current shift had before the drain's stop, as `delivery_resume` derives it
    /// (`current_before_stop` + `stop_evidence`): D2 a live offline session (after a stop it is
    /// `DRAINING`); D6 not when the shift's own document of the session was `CANCELLED` by a
    /// ruling; the current shift's closing document (a lifecycle lnd after its SHIFT_OPEN, live,
    /// exactly one, of the session) → `ClosingLocalPendingDrain`, else its live SHIFT_OPEN of the
    /// session → `OpenedLocalPendingDrain`, else that SHIFT_OPEN `Ack` → `Opened` (a fixture
    /// shift has no SHIFT_OPEN: not derivable) — a ruled-out document is not live; D7 that state
    /// equals what the stop recorded (`drain_stop_from`).
    fn state_before_the_stop(&self) -> Option<ShiftState> {
        let recorded = self.drain_stop_from?;
        if !matches!(
            self.session,
            Some(
                OfflineSessionState::Opening
                    | OfflineSessionState::Open
                    | OfflineSessionState::Draining
            )
        ) {
            return None;
        }
        let opened_at = self.shift_open_lnds.iter().next_back().copied();
        let own: Vec<i64> = self
            .shift_lifecycle_lnds
            .iter()
            .copied()
            .filter(|lnd| opened_at.is_none_or(|open| *lnd >= open))
            .collect();
        if own.iter().any(|lnd| {
            self.of_the_session(*lnd) && self.docs.get(lnd) == Some(&DocState::Cancelled)
        }) {
            return None;
        }
        let live = |lnd: &i64| {
            !self.ruled_out_lnds.contains(lnd)
                && self.docs.get(lnd).is_some_and(|s| {
                    !matches!(
                        s,
                        DocState::Aborted | DocState::Rejected | DocState::Cancelled
                    )
                })
        };
        let closing: Vec<i64> = own
            .iter()
            .copied()
            .filter(|lnd| !self.shift_open_lnds.contains(lnd))
            .filter(|lnd| live(lnd))
            .collect();
        let derived = match closing.as_slice() {
            [z] if self.of_the_session(*z) => Some(ShiftState::ClosingLocalPendingDrain),
            [] => match opened_at.filter(|open| live(open)) {
                Some(open) if self.of_the_session(open) => {
                    Some(ShiftState::OpenedLocalPendingDrain)
                }
                Some(open) if self.docs.get(&open) == Some(&DocState::Ack) => {
                    Some(ShiftState::Opened)
                }
                _ => None,
            },
            _ => None,
        };
        derived.filter(|state| *state == recorded)
    }

    /// Online SHIFT_OPEN.  Closed → Opening at acquire, then Opening → Opened
    /// once the doc crosses SEND.  ACK only confirms.
    ///
    /// RAGE W1 — the acquire-time `Closed → Opening` transition PERSISTS under
    /// an `ErrorRetryable` send outcome (e.g. `Superseded` →
    /// `ServerFiscalIdMismatch` → `WrapperBug` → `ErrorRetryable`,
    /// `error_routing.rs:350`, doc-type-agnostic).  Prod stamps `Opening` at
    /// acquire (`stage_acquire.rs:883-910`) and the confirm edge that would
    /// drive `Opening → Opened` runs ONLY inside `if let WireDecision::Sent`
    /// (`stage_send.rs:1758`), so a retryable send does NOT confirm and does
    /// NOT roll back — the shift rests at `Opening`.  The model must mirror
    /// that: the `ErrorRetryable` fall-through leaves the shift at `Opening`
    /// (mid-open), NOT reverted to `Closed` and NOT escalated to RMR (that is
    /// the `Rejected` arm only), with NO seed advance (advance-at-SEND / D2:
    /// `ErrorRetryable` has no sfn and never crosses the SEND boundary).
    fn apply_online_shift_open(&mut self, script: &DpsScript) -> ExpectedOutcome {
        if self.mode != NodeMode::Online || self.shift_state != ShiftState::Closed {
            return ExpectedOutcome::NoMutation;
        }
        if self.has_write_gate_blocker() {
            return ExpectedOutcome::NoMutation;
        }
        // `-12` is NOT fault-class — see the note on the same leaf in `apply_sell`:
        // S7-1 R3 retired the auto re-sign, so the shared HELD path below predicts
        // it exactly (doc rests `Sending`, node STOP_MODE, seed unmoved).

        let lnd = self.next_lnd;
        let previous_hash = self.seed;
        let unsigned_hash = synth_unsigned_hash(lnd);
        let doc_state = online_outcome_state(script);
        // spec §4 rows 1-4 — and what the SAME send did to the peer (see `PeerEffect`).
        self.move_peer_for_online_send(script, unsigned_hash);
        if doc_state == DocState::Sending {
            // CS-3 S7-1: a HELD online outcome (ambiguous / Superseded / transient after
            // CALL_STARTED) flips the node to STOP_MODE — record_outcome's early node-safety halt.
            self.mode = NodeMode::StopMode;
        }
        self.mint_doc(lnd, doc_state, previous_hash);
        self.shift_lifecycle_lnds.insert(lnd);
        self.shift_open_lnds.insert(lnd);
        self.next_lnd += 1;
        self.opened_by_the_asking_cashier();

        if Self::online_origin_advances_seed(doc_state) {
            self.seed = Some(unsigned_hash);
            self.shift_state = ShiftState::Opened;
            // Cross-shift cash carry (mirrors prod `cash_ledger.rs:14`
            // `opening_cash = prior shift's cash_balance_kop`): a fresh shift opens
            // with `cash_on_hand = <carry>`. The carry is the CLOSING drawer of the
            // last REAL close (set in `carry_cash_kop`); 0 for the FN's first shift
            // and after a non-persisting force-close. This replaces the old blanket
            // reset-to-0, which was only sound under the single-open-shift-per-fixture
            // assumption that the multi-shift alphabet (RAGE W1) broke — the
            // `Sell → Z → ShiftOpen → EPZ` counterexample where prod carries 15000.
            self.open_shift_cash_anchor();
        } else if doc_state == DocState::Rejected {
            // Operator decision 2026-12-13: a definite refusal (the routed `Rejected` target —
            // the same condition prod's reject arm keys on) did not open the shift; prod
            // quarantines it and the register has no active shift.
            self.shift_state = ShiftState::Closed;
            return ExpectedOutcome::NoIssuanceRow;
        } else {
            // RAGE W1 — `ErrorRetryable` (Superseded / WrapperBug): the
            // acquire-time `Closed → Opening` transition PERSISTS (prod does
            // not confirm and does not roll back a retryable send).  No seed
            // advance (D2 / advance-at-SEND), no RMR escalation.
            self.shift_state = ShiftState::Opening;
            // Cross-shift carry also applies to a HELD open: prod stamps the new
            // shift's opening `cash_balance_kop = <carry>` at ACQUIRE
            // (`stage_acquire.rs:883-910`), BEFORE the send outcome, so an
            // `Opening`-resting shift is read by `cash_on_hand_for_fn` (which
            // excludes only CLOSED/RMR/ERROR/CREATED) at the CARRIED opening — NOT
            // the stale prior-shift drawer. Counterexample (offline harness, seed
            // 2026-07-23): `[OfflineServiceIn, GoOnline, SellWithClosedShift,
            // OnlineShiftOpen([Superseded]), XReport]` → real 0 vs stale model
            // 15000. The Rejected arm above leaves no active shift (the quarantined
            // shift is excluded from the cash read), so it deliberately does NOT re-anchor.
            self.open_shift_cash_anchor();
        }

        ExpectedOutcome::Mutated(Mutation {
            lnd,
            doc_state,
            seed_after: self.seed,
            previous_hash,
            code_consumed: self.code_consumed_observable(),
            shift_state_after: Some(self.shift_state),
        })
    }

    /// Offline SHIFT_OPEN local issuance.  It consumes one offline code, advances
    /// the seed at OFFLINE_LOCAL_ACK, and leaves the shift pending drain.
    fn apply_offline_shift_open(&mut self) -> ExpectedOutcome {
        if self.mode != NodeMode::Offline {
            return ExpectedOutcome::NoMutation;
        }
        if self.session != Some(OfflineSessionState::Open) {
            return ExpectedOutcome::NoMutation;
        }
        // B10 — the `run_staged` hoist mints the lazy DocType=9 BEGIN for ANY
        // offline doc-type (HOLE-A fix), SHIFT_OPEN included, and it runs
        // BEFORE the business doc's acquire guards — but only for a doc its own
        // shift guard would admit (PRRO_GATE-12fx).  The same rule here, by the
        // model's own table: a SHIFT_OPEN over an open shift is refused
        // `SHIFT_ALREADY_OPEN` with no BEGIN, no code and no seed move.
        // Directed pin: `offline_shift_open_refused_after_lazy_begin_mints_begin_row`.
        if Self::shift_refusal(DocType::ShiftOpen, self.shift_state, true).is_some() {
            return ExpectedOutcome::NoMutation;
        }
        // A shift opened beside the closing one: the guard admitted it over CLPD.
        let beside = self.shift_state == ShiftState::ClosingLocalPendingDrain;
        // Operator's decision 2 of 2026-12-20 (PRRO_GATE-eww): an offline open of a CLOSED shift
        // is held to the close reserve of the shift it opens — prod's `enforce_offline_close_reserve`,
        // the same predicate as a sale's (`offline_close_reserve_held`: its own code + the BEGIN
        // if not issued + the Z), BEFORE the lazy BEGIN: a refused open mints neither, draws no
        // code, moves no seed (`OFFLINE_CODES_TOO_FEW_FOR_SHIFT`, row-less). The empty pool with
        // no BEGIN stays the BEGIN guard's (the hand-off inside the predicate) — NoMutation both.
        if self.offline_close_reserve_held() {
            return ExpectedOutcome::NoMutation;
        }
        // Item 5b — the cashier's shift is active on another register: production refuses
        // the offline open row-less BEFORE the lazy BEGIN (no row, lnd, code or seed move).
        if self.cashier_busy_elsewhere {
            return ExpectedOutcome::NoMutation;
        }
        // Beside a closing shift no BEGIN is minted (`begin_may_be_minted_for` leaves that open
        // out): the session's own precedes the closing document it needs.
        let closing_lnd = self.undelivered_close_in_open_session().filter(|_| beside);
        if !beside && !self.session_has_begin {
            if self.codes_too_few_for_a_begin() {
                return ExpectedOutcome::NoMutation;
            }
            self.session_has_begin = true;
            let begin_lnd = self.next_lnd;
            let begin_unsigned = synth_unsigned_hash(begin_lnd);
            self.mint_doc(begin_lnd, DocState::OfflineLocalAck, self.seed);
            self.offline_origin_lnds.insert(begin_lnd);
            self.session_from_lnd = Some(begin_lnd);
            self.next_lnd += 1;
            self.codes_consumed += 1;
            self.seed = Some(begin_unsigned);
        }
        if self.codes_consumed >= self.codes_issued || (beside && closing_lnd.is_none()) {
            // Shift-class offline docs are refused ROW-LESS on pool
            // exhaustion (the lane guard refuses pre-dispatch — unlike the
            // SELL/RETURN lane, whose exhausted business doc aborts WITH a
            // row at offline-ack).  Never behind a BEGIN minted just now: that
            // one is minted only with this doc's code beside its own.
            // Beside a closing shift whose close is not the session's own undelivered document:
            // `SHIFT_CLOSING_IN_FLIGHT`, row-less too.
            return ExpectedOutcome::NoMutation;
        }
        if let Some(closing_lnd) = closing_lnd {
            // The closing shift becomes detached; what it hands on is its drawer NOW (operator's
            // decision 1), before the drain has closed it.
            self.detached.push(DetachedShift {
                closing_lnd,
                state: ShiftState::ClosingLocalPendingDrain,
                opener: self.opener.clone(),
            });
            self.carry_cash_kop = self.cash_on_hand();
        }
        self.opened_by_the_asking_cashier();

        let lnd = self.next_lnd;
        let previous_hash = self.seed;
        let unsigned_hash = synth_unsigned_hash(lnd);
        self.mint_doc(lnd, DocState::OfflineLocalAck, previous_hash);
        self.shift_lifecycle_lnds.insert(lnd);
        self.shift_open_lnds.insert(lnd);
        self.offline_origin_lnds.insert(lnd);
        self.next_lnd += 1;
        self.codes_consumed += 1;
        self.seed = Some(unsigned_hash);
        self.shift_state = ShiftState::OpenedLocalPendingDrain;
        // Cross-shift cash carry (offline twin of `apply_online_shift_open`): a fresh
        // shift opens with `cash_on_hand = <carry>` (prod `cash_ledger.rs:14`). This
        // is the RE-AUDIT the old HARD-ZERO comment demanded once a real Z-close that
        // persists `cash_balance_kop` before a reopen entered the alphabet — the carry
        // is set at the offline drain finalize (the real close) / online Z, and is 0
        // for the FN's first shift or after a non-persisting force-close.
        self.open_shift_cash_anchor();

        ExpectedOutcome::Mutated(Mutation {
            lnd,
            doc_state: DocState::OfflineLocalAck,
            seed_after: self.seed,
            previous_hash,
            code_consumed: self.code_consumed_observable(),
            shift_state_after: Some(self.shift_state),
        })
    }

    /// Online Z_REPORT / close-shift.  This is the first Tier-1 shift-machine
    /// slice: Opened → Closing at acquire, then Closing → Closed once the doc
    /// crosses SEND.  ACK is confirmation; issuance is the SEND crossing.
    ///
    /// RAGE W1 — the acquire-time `Opened → Closing` transition PERSISTS under
    /// an `ErrorRetryable` send outcome (e.g. `Superseded` →
    /// `ServerFiscalIdMismatch` → `WrapperBug` → `ErrorRetryable`,
    /// `error_routing.rs:350`, doc-type-agnostic).  Prod stamps `Closing` at
    /// acquire (`stage_acquire.rs:917-935`) and the confirm edge that would
    /// drive `Closing → Closed` runs ONLY inside `if let WireDecision::Sent`
    /// (`stage_send.rs:1758`), so a retryable send does NOT confirm and does
    /// NOT roll back — the shift rests at `Closing`.  The model must mirror
    /// that: the `ErrorRetryable` fall-through leaves the shift at `Closing`
    /// (mid-close), NOT reverted to `Opened` and NOT escalated to RMR (that is
    /// the `Rejected` arm only), with NO seed advance (advance-at-SEND / D2:
    /// `ErrorRetryable` has no sfn and never crosses the SEND boundary).
    fn apply_online_z_report(&mut self, script: &DpsScript) -> ExpectedOutcome {
        if self.mode != NodeMode::Online || self.shift_state != ShiftState::Opened {
            return ExpectedOutcome::NoMutation;
        }
        // A live Z first quiesces the shift: the gate's strict pass finalizes the leading KVT2
        // run, refused or not.  If a receipt still holds the Z, reality refuses before minting a
        // Z row.
        for lnd in self.z_strict_pass().0 {
            self.docs.insert(lnd, DocState::Ack);
        }
        if self.has_z_quiescence_blocker() {
            return ExpectedOutcome::NoMutation;
        }
        // `-12` is NOT fault-class — see the note on the same leaf in `apply_sell`:
        // S7-1 R3 retired the auto re-sign, so the shared HELD path below predicts
        // it exactly (doc rests `Sending`, node STOP_MODE, seed unmoved).
        let lnd = self.next_lnd;
        let previous_hash = self.seed;
        let unsigned_hash = synth_unsigned_hash(lnd);
        let doc_state = online_outcome_state(script);
        // spec §4 rows 1-4 — and what the SAME send did to the peer (see `PeerEffect`).
        self.move_peer_for_online_send(script, unsigned_hash);
        if doc_state == DocState::Sending {
            // CS-3 S7-1: a HELD online outcome (ambiguous / Superseded / transient after
            // CALL_STARTED) flips the node to STOP_MODE — record_outcome's early node-safety halt.
            self.mode = NodeMode::StopMode;
        }
        self.mint_doc(lnd, doc_state, previous_hash);
        self.shift_lifecycle_lnds.insert(lnd);
        self.next_lnd += 1;
        // Paid receipts — the Z is built from the receipts counted right now (whatever its own
        // landing state: a refused Z keeps the payload it was signed with).
        self.predict_z(lnd);

        if Self::online_origin_advances_seed(doc_state) {
            self.seed = Some(unsigned_hash);
            self.shift_state = ShiftState::Closed;
            // Cross-shift carry: a real SHIFT_CLOSE persists the CLOSING drawer as
            // `shifts.cash_balance_kop` (prod `cash_ledger.rs:16`), which becomes the
            // NEXT shift's opening carry. Mirror it so a reopen after this Z sees the
            // carried balance (the `Sell → Z → ShiftOpen → EPZ` counterexample).
            self.carry_cash_kop = self.cash_on_hand();
        } else if doc_state == DocState::Rejected {
            // Operator decision 2026-12-13: a definite refusal (the routed `Rejected` target —
            // the same condition prod's reject arm keys on) did not close the shift; prod takes
            // it back `Closing → Opened` while the document rests as non-issued Rejected.
            self.shift_state = ShiftState::Opened;
            return ExpectedOutcome::NoIssuanceRow;
        } else {
            // RAGE W1 — `ErrorRetryable` (Superseded / WrapperBug): the
            // acquire-time `Opened → Closing` transition PERSISTS (prod does
            // not confirm and does not roll back a retryable send).  No seed
            // advance (D2 / advance-at-SEND), no RMR escalation.
            self.shift_state = ShiftState::Closing;
        }

        ExpectedOutcome::Mutated(Mutation {
            lnd,
            doc_state,
            seed_after: self.seed,
            previous_hash,
            code_consumed: self.code_consumed_observable(),
            shift_state_after: Some(self.shift_state),
        })
    }

    /// Offline Z_REPORT / close-shift.  Local issuance consumes an offline code,
    /// advances the seed at OFFLINE_LOCAL_ACK, and moves the shift into
    /// ClosingLocalPendingDrain.  Drain/GoOnline later closes or escalates it.
    fn apply_offline_z_report(&mut self) -> ExpectedOutcome {
        if self.mode != NodeMode::Offline {
            return ExpectedOutcome::NoMutation;
        }
        if self.session != Some(OfflineSessionState::Open) {
            return ExpectedOutcome::NoMutation;
        }
        // B10 — the lazy DocType=9 BEGIN precedes ANY first offline doc of the
        // session (the `run_staged` hoist), the offline Z included — but only
        // where the Z's own shift guard would admit it (see
        // `apply_offline_shift_open`): refused, it brings no BEGIN.
        if Self::shift_refusal(DocType::ZReport, self.shift_state, true).is_some() {
            return ExpectedOutcome::NoMutation;
        }
        if !self.session_has_begin {
            // PRRO_GATE-03el: the Z is not held to the close reserve; this count is its only one
            // (`OFFLINE_CODES_TOO_FEW_TO_CLOSE`, row-less, no code taken).
            if self.codes_too_few_for_a_begin() {
                return ExpectedOutcome::NoMutation;
            }
            self.session_has_begin = true;
            let begin_lnd = self.next_lnd;
            let begin_unsigned = synth_unsigned_hash(begin_lnd);
            self.mint_doc(begin_lnd, DocState::OfflineLocalAck, self.seed);
            self.offline_origin_lnds.insert(begin_lnd);
            self.session_from_lnd = Some(begin_lnd);
            self.next_lnd += 1;
            self.codes_consumed += 1;
            self.seed = Some(begin_unsigned);
        }
        if self.codes_consumed >= self.codes_issued {
            // Row-less refusal on exhaustion (see `apply_offline_shift_open`).
            return ExpectedOutcome::NoMutation;
        }

        let lnd = self.next_lnd;
        let previous_hash = self.seed;
        let unsigned_hash = synth_unsigned_hash(lnd);
        self.mint_doc(lnd, DocState::OfflineLocalAck, previous_hash);
        self.shift_lifecycle_lnds.insert(lnd);
        self.offline_origin_lnds.insert(lnd);
        self.next_lnd += 1;
        self.codes_consumed += 1;
        self.seed = Some(unsigned_hash);
        // Paid receipts — the offline Z is built now, from the receipts counted now (the
        // drain later sends these very bytes).
        self.predict_z(lnd);
        self.shift_state = ShiftState::ClosingLocalPendingDrain;
        // NOTE (fuzzer-refuted 2026-07-16): do NOT reset `cash_on_hand` here.
        // An offline Z_REPORT moves the shift to `ClosingLocalPendingDrain`,
        // which is the SAME shift (same `current_shift_id`) merely pending its
        // drain-time close — it is NOT yet CLOSED.  Prod's per-open-shift
        // `cash_on_hand_for_fn` (`cash_ledger.rs:398`) excludes only
        // {CLOSED, REQUIRES_MANUAL_RECONCILIATION, ERROR, CREATED}, so it STILL
        // reports this shift's full turnover until the drain actually closes it.
        // The offline shift-OPEN tail zeroes because THAT mints a brand-new
        // shift (fresh opening anchor 0); an offline Z-report does not.  A hard
        // zero here diverges (`harness_offline_seeded` shrinks to
        // `[Crash(Send), OfflineZReport, XReport]`: real 15000 != model 0).
        // The eventual close/reset is owned by the drain that transitions
        // `ClosingLocalPendingDrain → Closed`, not by the Z-report mint.

        ExpectedOutcome::Mutated(Mutation {
            lnd,
            doc_state: DocState::OfflineLocalAck,
            seed_after: self.seed,
            previous_hash,
            code_consumed: self.code_consumed_observable(),
            shift_state_after: Some(self.shift_state),
        })
    }

    /// A sell (or return when `is_return=true`) — the lane is the NODE MODE
    /// (the interpreter's `inline::run` dispatches by mode), not the op name.
    /// Online → per-script outcome; Offline → OFFLINE_LOCAL_ACK (consuming a
    /// code); any other mode → refused.
    ///
    /// **L0 INV-21 (cash-on-hand):**
    /// A RETURN with `is_return=true` is refused fail-closed (`NoMutation`) when
    /// `cash_on_hand < CASH_AMOUNT_KOP` (the cash floor). When it proceeds (or
    /// when `is_return=false` for a SELL), the model updates `cash_on_hand`:
    ///   - SELL:   `cash_on_hand += CASH_AMOUNT_KOP`
    ///   - RETURN: `cash_on_hand -= CASH_AMOUNT_KOP`
    ///
    /// Both only when the doc IS actually issued (online: seed advances / not
    /// Rejected; offline: OLA assigned).  Aborted / Rejected rows do NOT change
    /// cash (no issued receipt was produced).
    ///
    /// **Offline RETURN note:** the L1 guard fires pre-inbox (pre-convert) in
    /// prod, so it fires BEFORE the offline code is consumed.  In the model we
    /// apply the same ordering: check cash BEFORE any lazy-BEGIN or code
    /// accounting.
    fn apply_sell(&mut self, script: &DpsScript, is_return: bool) -> ExpectedOutcome {
        self.apply_receipt(script, is_return, ReceiptMoney::fixture(is_return))
    }

    /// Paid receipts — [`Self::apply_sell`] for a receipt whose money is `money` (the fixture's
    /// one cash leg, the L5 probe's, or a paid shape's): its drawer leg and Z form rows are
    /// recorded at mint, and the online RETURN's in-lease drawer floor is checked against ITS cash
    /// leg (production sums the RETURN's cash legs, `stage_acquire` 6b‴‴; a card-only RETURN
    /// takes nothing out and is not checked).
    fn apply_receipt(
        &mut self,
        script: &DpsScript,
        is_return: bool,
        money: ReceiptMoney,
    ) -> ExpectedOutcome {
        if !self.shift_is_open() {
            return ExpectedOutcome::NoMutation;
        }
        let cash_out = money.cash_out();

        // ── INV-21 in-lease cash-floor check (HOLE 2 fix) ─────────────────────────
        // The in-lease guard in `stage_acquire` (Step 6b‴‴) is IN the fuzzer's
        // lane for ONLINE mode.  When `cash_on_hand < CASH_AMOUNT_KOP`, the guard
        // refuses PRE-MINT (no lnd, no row, audit-only) → NoMutation + no cash delta.
        //
        // ONLINE-ONLY: the guard is scoped to `channel == Channel::Online` in prod.
        // Offline mode has B10 lazy-BEGIN interposition complexity: a BEGIN doc may
        // fire before the RETURN lands at the in-lease check.  The offline lane is
        // already protected by the pre-inbox L1 guard (convert.rs); we do not model
        // the in-lease refusal for offline here (it would require "BEGIN fires, RETURN
        // refused" multi-doc prediction).
        //
        // Only applies when is_return=true (SELL is never gated by INV-21).
        if is_return
            && self.shift_is_open()
            && self.mode == NodeMode::Online
            && cash_out > 0
            && self.cash_on_hand() < cash_out
        {
            // In-lease guard fires (online mode): RETURN refused, no row, no cash delta.
            return ExpectedOutcome::NoMutation;
        }

        match self.mode {
            NodeMode::Online => {
                // A.3 PR-C (D5 gate, acquire layer) — an ONLINE mint is refused
                // PRE-MINT while a non-issued sibling rests on the FN (the
                // ER-parked interleave).  No lnd, no row, no seed change →
                // NoMutation (a refused-no-row sell, same class as the
                // dispatcher-mode refusals below).  This precedes ALL wire-script
                // handling: the acquire refusal fires before sign/send, so the
                // script is never consumed.  Offline mints are NOT gated.
                if self.has_write_gate_blocker() {
                    return ExpectedOutcome::NoMutation;
                }
                // Server{-12} ERROR_BAD_HASH_PREV used to bail to `Fault` here on the
                // premise that the bounded MAC-recovery orchestrator fired "one auto
                // re-sign + retry" whose second wire the single-shot stub could not
                // serve.  CS-3 S7-1 R3 RETIRED that orchestrator: there is no second
                // wire.  The contract is now deterministic and pinned
                // (`invariant_fuzzer::minus_12_holds_the_node_and_rests_the_doc_sending`
                // + `write_path_stage4_send::minus_12_bad_hash_prev_records_held_stop_no_second_wire`):
                // the doc RESTS `Sending` under the hold, the node halts to STOP_MODE,
                // the seed does NOT advance and the recovery counter stays 0.  Every
                // one of those falls out of the shared HELD path below, so `-12` is an
                // ordinary predictable mutation — no fault-bucket exemption.
                let lnd = self.next_lnd;
                let previous_hash = self.seed;
                let unsigned_hash = synth_unsigned_hash(lnd);
                let doc_state = online_outcome_state(script);
                // spec §4 rows 1-4 — and what the SAME send did to the peer (see `PeerEffect`).
                self.move_peer_for_online_send(script, unsigned_hash);
                if doc_state == DocState::Sending {
                    // CS-3 S7-1: a HELD online outcome flips the node to STOP_MODE.
                    self.mode = NodeMode::StopMode;
                }
                self.mint_doc(lnd, doc_state, previous_hash); // the row IS minted (lnd allocated)
                self.next_lnd += 1;
                // L0 cash leg — recorded AT MINT, whatever state the doc landed in (bd
                // PRRO_GATE-6hl).  Prod stores the payment in `payload_json` when the row is
                // written and lets `counted_in_turnover` decide on every read; the model does
                // the same, so a doc that enters the counted set LATER (an operator completion
                // CAS'ing `Sending → Sent`) brings its leg with it, with no hook here.  The
                // leg of a doc that never counts (`Rejected`) is inert by the predicate.
                // Paid receipts: the receipt's own drawer leg (net of change) and Z form rows.
                self.record_receipt_money(lnd, &money);
                // A.3 / C6 — online-origin advances the seed at the SEND crossing
                // (`Sent`+, matching prod advance-at-SEND), NOT only at `ACK`.
                // A pre-SENT outcome (`Rejected` / `ErrorRetryable`, no sfn) does
                // NOT advance — mirrors `fiscal_documents::is_issued` (SSOT fn
                // `online_origin_advances_seed`, cross-checked by the D7 tooth).
                if Self::online_origin_advances_seed(doc_state) {
                    self.seed = Some(unsigned_hash);
                }
                // A DPS document-reject CAS's the row Sending→Rejected but
                // `inline::run` returns Err(DpsRejected) → the interpreter reports
                // Refused.  The row is a NON-ISSUED artifact (no seed advance), so
                // the model reports NoMutation (the lnd was still consumed, so
                // next_lnd / docs stay in sync with reality).
                if doc_state == DocState::Rejected {
                    return ExpectedOutcome::NoIssuanceRow;
                }
                // L0 cash counts from the ISSUANCE boundary, not from ACK.
                //
                // bd PRRO_GATE-a6n resolved the question the old NOTE here parked as
                // "a policy question, follow-up, not blocking" — and resolved it
                // AGAINST the old behaviour.  Prod's turnover predicate is
                // `fiscal_documents::counted_in_turnover`, which for the online lane
                // counts from the `Sending → Sent` CAS (where A.3 stamps the sfn and
                // advances the seed), not from ACK.  The authority is the reference
                // PRRO our cash formula was ported from: WebCheck writes the receipt
                // into its journal — and thereby into turnover — the instant the DPS
                // submit returns a fiscal number (`StringXML.cs:1382`), with no
                // quittance wait and no delivery predicate anywhere in the aggregate
                // (`Reports.cs:50-84`).
                //
                // That boundary is applied by `Self::counted_in_turnover` on every read of
                // `cash_on_hand()` (it reuses the model's OWN lane SSOTs, so it cannot drift
                // from the seed predicate the same op used above) — the mint above only
                // RECORDS the leg (bd PRRO_GATE-6hl).
                ExpectedOutcome::Mutated(Mutation {
                    lnd,
                    doc_state,
                    seed_after: self.seed,
                    previous_hash,
                    // Cumulative observable: an online sell consumes NO code, but
                    // the real doc still reports the codes a PRIOR offline sell
                    // consumed (read-back is `COUNT(*) consumed`, not per-op).
                    code_consumed: self.code_consumed_observable(),
                    shift_state_after: None,
                })
            }
            NodeMode::Offline => {
                if self.session != Some(OfflineSessionState::Open) {
                    // No active session: reality reaches SIGNED, then offline-ack
                    // refuses (NoActiveSession, post-sign) → non-issued Aborted row.
                    return self.mint_aborted_refusal();
                }

                // T2 (RULING 3.5) — offline code CLOSE-RESERVE gate, mirrored from
                // prod `enforce_offline_close_reserve` (services/write_path/inline.rs).
                // An ordinary offline SELL/RETURN is refused fail-closed PRE-MINT
                // (row-less 503 `OFFLINE_CODE_RESERVE_HELD` → the interpreter reports
                // Refused; NO ledger mutation) when granting its code would leave
                // fewer free codes than the shift needs to CLOSE offline:
                //   reserve = (BEGIN missing ? 1 : 0) + (offline Z needed ? 1 : 0)
                //             + 1 (the BEGIN of a next session)
                //   admit  ⟺  free_codes >= 1 + reserve
                // Here the shift is Open (asserted above) → a Z is still owed, so the
                // Z term is 1.  BEGIN "present" == `session_has_begin` (the model's
                // ISSUED-BEGIN flag; a not-yet-minted BEGIN counts as missing, so its
                // code is reserved).  This fires BEFORE the lazy-BEGIN mint below,
                // exactly as prod fires before `ensure_offline_session_begin` — so a
                // refused SELL mints neither the BEGIN nor the business doc.  Invariant:
                // «a shift is NEVER wedged un-closable for lack of a code».
                if self.offline_close_reserve_held() {
                    return ExpectedOutcome::NoMutation;
                }

                // B10 — LAZY DocType=9 BEGIN, predicted INDEPENDENTLY (first
                // principles; NOT read from the impl).  On the FIRST offline doc of
                // a session (`!session_has_begin`) the impl lazily mints+signs+OLAs
                // the BEGIN BEFORE the business doc: lowest lnd, consumes code#1,
                // chains off the pre-op tip, advances the seed to its own unsigned
                // hash.  Code accounting re-derived vs the impl:
                //   - 0 codes → BEGIN signs bare → offline-ack ABORTS it, and the
                //     lazy-BEGIN gate fail-closes the business doc BEFORE it mints
                //     (503) → NO row at all (the pre-mint pool-empty guard in
                //     `ensure_offline_session_begin` refuses BEFORE minting a BEGIN).
                //   - 1 code → BEGIN(OLA, code#1); business doc finds empty pool →
                //     aborts (Aborted).  Two rows.
                //   - ≥2 codes → BEGIN(OLA, code#1) + business(OLA, code#2).
                if !self.session_has_begin {
                    if self.codes_consumed >= self.codes_issued {
                        // 0 codes → the pre-mint pool guard refuses the whole op
                        // RETRYABLE (503) WITHOUT minting a BEGIN or the business
                        // doc → NO ledger mutation (NOT an Aborted row).  Do NOT set
                        // `session_has_begin` — no BEGIN was minted.
                        return ExpectedOutcome::NoMutation;
                    }
                    self.session_has_begin = true; // the BEGIN row now rests (OLA)
                    let begin_lnd = self.next_lnd;
                    let begin_unsigned = synth_unsigned_hash(begin_lnd);
                    self.mint_doc(begin_lnd, DocState::OfflineLocalAck, self.seed);
                    self.offline_origin_lnds.insert(begin_lnd);
                    self.session_from_lnd = Some(begin_lnd);
                    self.next_lnd += 1;
                    self.codes_consumed += 1;
                    self.seed = Some(begin_unsigned);
                    // fall through to the business doc (chains off the BEGIN's seed).
                }

                // The business doc — after any lazy BEGIN above.
                if self.codes_consumed >= self.codes_issued {
                    // Pool exhausted for the business doc → offline-ack aborts it.
                    return self.mint_aborted_refusal();
                }
                let lnd = self.next_lnd;
                let previous_hash = self.seed;
                let unsigned_hash = synth_unsigned_hash(lnd);
                // Offline issuance → OFFLINE_LOCAL_ACK, advances the seed THERE
                // (spec §6 offline lane); stays issued through later drain states.
                self.mint_doc(lnd, DocState::OfflineLocalAck, previous_hash);
                // A.3 PR-C — mark offline-origin: a later drain-Superseded may
                // park this lnd at ErrorRetryable, which stays ISSUED (offline)
                // and MUST NOT be read as a D5-gate blocker.
                self.offline_origin_lnds.insert(lnd);
                self.next_lnd += 1;
                self.codes_consumed += 1;
                self.seed = Some(unsigned_hash);
                // L0 cash-on-hand update: offline-origin doc is issued at OLA (paid receipts:
                // the receipt's own leg, net of change, and its Z form rows).
                self.record_receipt_money(lnd, &money);
                ExpectedOutcome::Mutated(Mutation {
                    lnd,
                    doc_state: DocState::OfflineLocalAck,
                    seed_after: self.seed,
                    previous_hash,
                    // Cumulative observable (this op's consume is now counted).
                    code_consumed: self.code_consumed_observable(),
                    shift_state_after: None,
                })
            }
            // GoingOnline / Blocked / etc — a sell is refused by the POST-SIGN
            // DISPATCHER (PostSignRoute::Refused, e.g. NodeGoingOnline).  Unlike
            // the OFFLINE-ack refusals above (which abort a COMMITTED SIGNED doc →
            // Aborted), the dispatcher-mode refusal leaves NO committed doc
            // (verified via the interpreter: ledger unchanged) — so no mutation,
            // no row.
            _ => ExpectedOutcome::NoMutation,
        }
    }

    /// `Drain` runs only in `GoingOnline` (else a no-op refusal); it advances
    /// the OFFLINE_LOCAL_ACK backlog per the wire script.
    fn apply_drain(&mut self, script: &DpsScript) -> ExpectedOutcome {
        if self.mode != NodeMode::GoingOnline {
            return ExpectedOutcome::NoMutation;
        }
        // AUD-K8-1 guard (backlog_drain.rs:725): a drain re-tick on a
        // manual-recon FN is a NO-OP — the model encodes the guard so the
        // differential CATCHES a reverted re-drive (the teeth-test mechanism).
        // MUST precede the eligibility check (RMR is NOT drain-eligible).
        // One case goes on: the session finished beside the shift.
        if self.shift_state == ShiftState::RequiresManualReconciliation {
            return self.drain_beside_the_shift(script);
        }
        // A drain on a NON-eligible shift (e.g. a force-closed shift) FAILS LOUD
        // in the real seam on a reject — outside the clean predictive scope.
        if !self.shift_is_drain_eligible() {
            return ExpectedOutcome::Fault;
        }
        self.drain_backlog(script)
    }

    /// `GoOnline` is the one real transition op: the probe flips
    /// `Offline → GoingOnline` (skipped — no-op — if not Offline), then the
    /// drain advances the backlog (`GoingOnline → Online`).
    fn apply_go_online(&mut self, script: &DpsScript) -> ExpectedOutcome {
        // A GoingOnline start is as real as an Offline one: the REAL seam
        // (probe + drain) proceeds from the very mid-transition mode it
        // completes — e.g. `OfflineSellDuringGoingOnline` forces the node
        // there and does not restore. Restricting the model to an Offline
        // start left its backlog un-drained while the real drain ACKed it
        // (nightly find 2026-06-27; the seed replays first from the committed
        // corpus). Script consumption is identical from either start: the
        // probe feeds off the separate status queue, the script goes wholly
        // to the drain (`interp::go_online`).
        // Nothing takes a register online whose registration is in doubt: only "registered" does.
        let on_its_way = matches!(self.mode, NodeMode::Offline | NodeMode::GoingOnline);
        if !on_its_way || self.suspected {
            return ExpectedOutcome::NoMutation;
        }
        // AUD-K8-1 mirror (same as `apply_drain`): with a GoingOnline start
        // modeled, RMR+GoingOnline is reachable (a drain reject escalates to
        // RMR and leaves the node GoingOnline) — a GoOnline re-tick on a
        // manual-recon FN must predict NO ledger mutation, because the real
        // drain's RMR re-entry guard (backlog_drain.rs:725) makes it a no-op — but for the
        // session finished beside the shift.
        if self.shift_state == ShiftState::RequiresManualReconciliation {
            return self.drain_beside_the_shift(script);
        }
        self.mode = NodeMode::GoingOnline;
        // Same eligibility deferral as `apply_drain` — a drain over a
        // non-eligible shift is outside the clean predictive scope.
        if !self.shift_is_drain_eligible() {
            return ExpectedOutcome::Fault;
        }
        self.drain_backlog(script)
    }

    /// A drain over a shift in manual reconciliation: a no-op, but for the session the drain
    /// finishes beside the shift (`delivery_resume::session_to_finish_beside_the_shift`, in the
    /// model's own terms): a ruling cancelled the shift's own document of the live session, and
    /// every document of it is `ACK`, never owed or ruled out. Then the END (or none) and `ONLINE`,
    /// the shift not moved. An END already there is deferred (Fault): whose it is — on its way, or
    /// refused — the model does not hold.
    fn drain_beside_the_shift(&mut self, script: &DpsScript) -> ExpectedOutcome {
        if !self.session_is_finished_beside_the_shift() {
            return ExpectedOutcome::NoMutation;
        }
        if self.session_has_end || self.end_refused {
            return ExpectedOutcome::Fault;
        }
        self.mode = NodeMode::GoingOnline;
        self.drain_backlog(script)
    }

    /// The condition of [`Self::drain_beside_the_shift`]; the shift is in manual reconciliation.
    pub fn session_is_finished_beside_the_shift(&self) -> bool {
        let opened_at = self.shift_open_lnds.iter().next_back().copied();
        let of_the_session = |lnd: &&i64| self.of_the_session(**lnd);
        let own_cancelled = self
            .shift_lifecycle_lnds
            .iter()
            .filter(|lnd| opened_at.is_none_or(|open| **lnd >= open))
            .filter(of_the_session)
            .any(|lnd| self.docs.get(lnd) == Some(&DocState::Cancelled));
        let done = self
            .docs
            .iter()
            .filter(|(lnd, _)| of_the_session(lnd))
            .all(|(lnd, state)| {
                self.ruled_out_lnds.contains(lnd)
                    || matches!(
                        state,
                        DocState::Ack | DocState::Cancelled | DocState::Aborted
                    )
            });
        let live = matches!(
            self.session,
            Some(OfflineSessionState::Open | OfflineSessionState::Draining)
        );
        live && own_cancelled && done && self.ruled_out_lnds.iter().any(|l| self.of_the_session(*l))
    }

    /// The post-step of a ruling over a shift the tax service never opened
    /// (`delivery_resume::close_unopened_shift`): its offline opening `CANCELLED` and nothing of the
    /// shift alive — closed, the cash it was opened with handed on.
    fn close_a_shift_never_opened(&mut self) {
        let Some(open) = self.shift_open_lnds.iter().next_back().copied() else {
            return;
        };
        let never = self.offline_origin_lnds.contains(&open)
            && self.docs.get(&open) == Some(&DocState::Cancelled)
            && self.docs.range(open..).all(|(lnd, state)| {
                self.ruled_out_lnds.contains(lnd)
                    || matches!(
                        state,
                        DocState::Aborted | DocState::Rejected | DocState::Cancelled
                    )
            });
        if never
            && self.shift_state == ShiftState::RequiresManualReconciliation
            && self.mode == NodeMode::GoingOnline
        {
            self.shift_state = ShiftState::Closed;
            self.drain_stop_from = None;
        }
    }

    /// Predict the drain of the OFFLINE_LOCAL_ACK backlog (ordered by lnd) per
    /// the script's leading send response:
    ///   - leading `Ack` → every backlog doc OFFLINE_LOCAL_ACK → ACK; a full
    ///     drain CAS's `GoingOnline → Online`.  The seed does NOT re-advance —
    ///     offline-origin docs advanced it at issuance (spec §6).
    ///   - leading `Reject` → strict-sequential halt-on-reject (K8): the first
    ///     backlog doc → REJECTED, the shift → RequiresManualReconciliation, the
    ///     rest are held (stay OFFLINE_LOCAL_ACK).
    ///   - empty backlog → eligible-empty: `GoingOnline → Online`, no mutation.
    ///   - other leading responses (timeout / superseded / bad-hash / not-found)
    ///     → Fault (deferred; the full per-response drain semantics are an agreed
    ///     follow-up — see plan §4 / Task 4 scope note).
    ///
    /// bd `PRRO_GATE-ljsc` — over a refused END the next one is not due (`session_end::due`): the
    /// session stays as it is. A backlog made by hand meanwhile is delivered, which is deferred.
    fn drain_backlog(&mut self, script: &DpsScript) -> ExpectedOutcome {
        let owed = self.docs.values().any(|state| {
            matches!(
                state,
                DocState::OfflineLocalAck
                    | DocState::Sent
                    | DocState::Kvt1
                    | DocState::Kvt2
                    | DocState::ErrorRetryable
            )
        });
        match (self.end_refused, owed) {
            (false, _) => self.drain_to_the_end(script),
            (true, false) => ExpectedOutcome::NoMutation,
            (true, true) => ExpectedOutcome::Fault,
        }
    }

    /// The END of the session refused before it had a number: a row never issued.
    fn refuse_the_end(&mut self, backlog: &[i64]) -> ExpectedOutcome {
        for lnd in backlog {
            self.docs.insert(*lnd, DocState::Ack);
        }
        if let Some(last) = backlog.last() {
            self.peer_accepts(synth_unsigned_hash(*last));
        }
        let end_lnd = self.next_lnd;
        self.next_lnd += 1;
        self.mint_doc(end_lnd, DocState::Rejected, self.seed);
        self.end_refused = true;
        ExpectedOutcome::Mutated(Mutation {
            lnd: end_lnd,
            doc_state: DocState::Rejected,
            seed_after: self.seed,
            previous_hash: self.seed,
            code_consumed: None,
            shift_state_after: Some(self.shift_state),
        })
    }

    /// [`Self::drain_backlog`] of a session whose END was not refused.
    fn drain_to_the_end(&mut self, script: &DpsScript) -> ExpectedOutcome {
        // The REAL drain re-drives the WHOLE cohort — offline-origin docs in
        // OFFLINE_LOCAL_ACK / SENT / KVT1 / ERROR_RETRYABLE / KVT2 (see
        // `list_drain_candidates_for_fn_ordered_by_lnd`).  The pure model
        // predicts ONLY the CLEAN case where the cohort is entirely
        // OFFLINE_LOCAL_ACK.  If a PRIOR (exotic / partial) drain left a doc
        // mid-wire (SENT / KVT1 / ERROR_RETRYABLE / KVT2), re-driving it is the
        // deferred per-response drain follow-up (plan §4) → defer to Fault (the
        // harness re-syncs and does NOT differential-check it).  This NEVER
        // masks the K8 teeth: the RMR guard in `apply_drain` runs FIRST, and the
        // K8 backlog rests at OFFLINE_LOCAL_ACK / REJECTED (neither is mid-wire).
        let cohort_has_midwire = self.docs.values().any(|st| {
            matches!(
                st,
                DocState::Sent | DocState::Kvt1 | DocState::ErrorRetryable | DocState::Kvt2
            )
        });
        if cohort_has_midwire {
            return ExpectedOutcome::Fault;
        }
        let backlog: Vec<i64> = self
            .docs
            .iter()
            .filter(|(_, st)| **st == DocState::OfflineLocalAck)
            .map(|(lnd, _)| *lnd)
            .collect();
        if backlog.is_empty() {
            // Nothing to drain: the drain CAS's GoingOnline → Online (eligible). A session with a
            // ruled-out document is completed (`fiscal_documents::session_drain_completable`,
            // `RuledOut`): the tax service having accepted something of it, its END is sent; else
            // it is closed here without one.
            let of_session = |state: DocState| {
                self.docs
                    .iter()
                    .any(|(lnd, st)| *st == state && self.of_the_session(*lnd))
            };
            let ruled_out = self
                .ruled_out_lnds
                .iter()
                .any(|lnd| self.of_the_session(*lnd));
            if !(ruled_out && of_session(DocState::Ack)) || self.session_has_end {
                self.mode = NodeMode::Online;
                return ExpectedOutcome::NoMutation;
            }
            if !matches!(
                script.0.as_slice(),
                [WireResponse::Ack, WireResponse::Ack, ..] | [WireResponse::Aimed { .. }, ..]
            ) {
                return ExpectedOutcome::Fault; // the END is not accepted at once: deferred
            }
        }
        let previous_hash = self.seed; // unchanged by drain (offline already advanced)
        match script.0.as_slice() {
            // bd `PRRO_GATE-ljsc` — the END refused before it had a number: every document before
            // it is taken, the END is a row never issued (D2: its local number consumed, the seed
            // not advanced), and nothing else is touched — the finalize that would move the shift
            // comes after the END. A document of the backlog refused, or an END whose answer
            // cannot be used, is deferred.
            [WireResponse::Aimed { from_end, how }, ..] => {
                let the_end = crate::op::aimed_at(*from_end, backlog.len()) == backlog.len();
                let refused = matches!(
                    how,
                    crate::op::Aim::SignerNotRegistered | crate::op::Aim::SessionRefused
                );
                if the_end && refused && !self.session_has_end {
                    self.refuse_the_end(&backlog)
                } else {
                    ExpectedOutcome::Fault
                }
            }
            // Pure AckPath ([Ack, Ack]) only — [Ack, NotFound] is NOT an
            // all-ACK drain (it holds at SENT), so it falls through to Fault.
            [WireResponse::Ack, WireResponse::Ack, ..] => {
                for lnd in &backlog {
                    self.docs.insert(*lnd, DocState::Ack);
                }
                // spec §4 row 6 — the peer advances PER DOCUMENT as each drains, so after a full
                // drain it rests on the LAST one.  Our own seed does not re-advance here (offline
                // origin advanced it at issuance): this is exactly the asymmetry phase A proved is
                // only true per-DOCUMENT, never per-node-seed.
                if let Some(last) = backlog.last() {
                    self.peer_accepts(synth_unsigned_hash(*last));
                }
                // Tier-1 shift resolution — a full-ACK drain resolves a
                // pending-drain shift BEFORE the END mints (the impl confirms
                // the shift edge on the content backlog, then mints the END at
                // drain finalize), so the END's Mutation carries the
                // post-transition shift state.
                match self.shift_state {
                    ShiftState::OpenedLocalPendingDrain => {
                        self.shift_state = ShiftState::Opened;
                    }
                    ShiftState::ClosingLocalPendingDrain => {
                        self.shift_state = ShiftState::Closed;
                        // Cross-shift carry (offline twin of the online Z-close): the drain
                        // finalize is the REAL close that persists `cash_balance_kop`, so the
                        // next shift-open carries this drawer (symmetry with online).
                        self.carry_cash_kop = self.cash_on_hand();
                    }
                    _ => {}
                }
                // The same finalize closes every detached shift; the open shift's drawer already
                // holds what they handed on, so the carry is not theirs to move.
                self.detached.clear();
                // B10 END-online fix — at drain finalize the DocType=10 END is
                // minted + sent LAST as an ONLINE ISSUANCE (predicted
                // INDEPENDENTLY).  The impl (`ensure_and_drain_session_end`) mints
                // the END at EVERY content-Eligible drain of a bound-shift offline
                // session, gated ONLY on shift presence + `!already-END` — NOT on
                // BEGIN presence (`backlog_drain` skips only on a NULL shift; there
                // is no BEGIN-existence gate).  In normal production a BEGIN always
                // precedes the backlog (the `inline::run` hoist mints it for the
                // first offline doc), so BEGIN presence and END-mint coincide.  The
                // ONE case where they part is a production-UNREACHABLE fuzzer state:
                // `crash_after_sign` stages an offline SELL DIRECTLY (bypassing the
                // `inline::run` BEGIN hoist), so a `Crash(Sign), RepeatReboot,
                // GoOnline` leaves a drainable offline backlog with NO BEGIN — and
                // the real drain still mints the END (real `{1:Ack, 2:Ack}`).  So
                // the model matches the impl: mint the END on any non-empty eligible
                // drain, once-only (`session_has_end`), independent of BEGIN.
                //
                // ONLINE ISSUANCE semantics: the END is `fs_mode='ONLINE'` (bare
                // `<MAC>`), so it consumes NO offline code (`codes_consumed`
                // UNCHANGED — NOT offline-origin) and advances the ONLINE seed at
                // the `Sending → Sent` CAS (advance-at-SEND), NOT at offline-ack.
                // Its issuance is independent of the offline pool — it ALWAYS issues
                // + drains to ACK on the AckPath drain (no pool-exhausted Abort
                // branch: an online issuance never needs a code).
                if !self.session_has_end {
                    self.session_has_end = true;
                    let end_lnd = self.next_lnd;
                    let end_prev = self.seed; // END chains off the last content doc
                    let end_unsigned = synth_unsigned_hash(end_lnd);
                    self.next_lnd += 1;
                    // Online issuance → ACK via drain (Sent→Kvt2→Ack) + finalize.
                    // Advance the ONLINE seed to the END's unsigned hash (mirrors
                    // the impl's advance-at-SEND).  NO code consumed, NOT added to
                    // `offline_origin_lnds` (it is online-origin).
                    self.mint_doc(end_lnd, DocState::Ack, end_prev);
                    self.seed = Some(end_unsigned);
                    // spec §4 row 7 — the END is minted AND sent here, and accepted, so the peer
                    // moves onto it too.  (rev1's drain row had this wrong: the END is an ONLINE
                    // issuance, not a replay of an already-issued offline document.)
                    self.peer_accepts(end_unsigned);
                    self.mode = NodeMode::Online;
                    return ExpectedOutcome::Mutated(Mutation {
                        lnd: end_lnd,
                        doc_state: DocState::Ack,
                        seed_after: self.seed,
                        previous_hash: end_prev,
                        code_consumed: None,
                        shift_state_after: Some(self.shift_state),
                    });
                }
                self.mode = NodeMode::Online; // full drain → GoingOnline → Online
                let tip = *backlog.last().expect("backlog is non-empty");
                ExpectedOutcome::Mutated(Mutation {
                    lnd: tip,
                    doc_state: DocState::Ack,
                    seed_after: self.seed,
                    previous_hash,
                    code_consumed: None,
                    shift_state_after: Some(self.shift_state),
                })
            }
            // bd `PRRO_GATE-6ax5` — "not registered" is said of the register, not of the document:
            // the head rests as after a lost answer, under the stop, and no shift is touched.
            [WireResponse::NotRegistered, ..] => {
                let first = backlog[0];
                self.docs.insert(first, DocState::Sending);
                self.mode = NodeMode::StopMode;
                ExpectedOutcome::Mutated(Mutation {
                    lnd: first,
                    doc_state: DocState::Sending,
                    seed_after: self.seed,
                    previous_hash,
                    code_consumed: None,
                    shift_state_after: Some(self.shift_state),
                })
            }
            [WireResponse::Reject, ..] => {
                let first = backlog[0];
                // CS-3 S7-1: a drain reject of an OFFLINE_LOCAL_ACK backlog doc is a recorded HOLD
                // — record_outcome commits PENDING_APPLY + STOP and the Sending→Rejected doc CAS is
                // deferred to APPLY (never runs), so the HEAD doc rests SENDING, NOT terminal Rejected.
                self.docs.insert(first, DocState::Sending);
                // frt: the stop records the state it moved the shift from.
                self.drain_stop_from = Some(self.shift_state);
                self.shift_state = ShiftState::RequiresManualReconciliation;
                self.stop_the_detached_shifts();
                // CS-3 S7-1: the offline-origin reject-hold flips the node to STOP_MODE
                // (record_outcome's `offline_reject_hold` early halt); seed unchanged; no 2nd wire
                // (S7-2 fence). The STOP is cleared only by operator completion.
                self.mode = NodeMode::StopMode;
                ExpectedOutcome::Mutated(Mutation {
                    lnd: first,
                    doc_state: DocState::Sending,
                    seed_after: self.seed,
                    previous_hash,
                    code_consumed: None,
                    shift_state_after: Some(self.shift_state),
                })
            }
            // U1 D5 — Superseded tip: the strict-sequential drain escalates to manual.
            // CS-3 S7-1: a Superseded (ServerFiscalIdMismatch → WrapperBug) after CALL_STARTED is a
            // recorded HOLD — the HEAD backlog doc rests SENDING under PENDING_APPLY (the doc CAS is
            // deferred to APPLY, never runs), NOT ERROR_RETRYABLE; the shift → RMR (EscalateManual,
            // M3b §16.7); mode stays GoingOnline; successors held at OFFLINE_LOCAL_ACK; the seed does
            // NOT re-advance (offline-origin advanced it at issuance).
            [held @ (WireResponse::Superseded | WireResponse::HeldWithPeer(_)), ..] => {
                let first = backlog[0];
                self.docs.insert(first, DocState::Sending);
                // spec §4 row 9 — the held/ambiguous outcome is generator-chosen, and rev1 scoped
                // that to the online lane WRONGLY: the drain lane meets it identically.  The bare
                // `Superseded` leaf still says nothing about the peer, so the model states its
                // ignorance; PHASE C-2's annotated twin names it, and the mirror keeps its teeth
                // for the whole rest of the run.  This lane is where the ignorance was
                // CONCENTRATED (the measured offline gate, spec §9), so this arm is most of what
                // C-2 buys.
                match held {
                    WireResponse::HeldWithPeer(PeerTruth::Took) => {
                        self.peer_accepts(synth_unsigned_hash(first));
                    }
                    WireResponse::HeldWithPeer(PeerTruth::NotTook) => {}
                    _ => self.peer_unknown = true,
                }
                // frt: the stop records the state it moved the shift from.
                self.drain_stop_from = Some(self.shift_state);
                self.shift_state = ShiftState::RequiresManualReconciliation;
                self.stop_the_detached_shifts();
                // CS-3 S7-1: the WrapperBug HOLD flips the node to STOP_MODE (record_outcome halt).
                self.mode = NodeMode::StopMode;
                ExpectedOutcome::Mutated(Mutation {
                    lnd: first,
                    doc_state: DocState::Sending,
                    seed_after: self.seed,
                    previous_hash,
                    code_consumed: None,
                    shift_state_after: Some(self.shift_state),
                })
            }
            // U1 D5 — send Ack'd this tick, then last_chk NotFound: this is the
            // SentFresh confirm path → StructuralDrift, so the freshly-sent HEAD
            // doc is HELD at SENT (no CAS); shift unchanged, mode stays
            // GoingOnline, successors held, seed unchanged.  NB (CS-3 S7-1
            // F2-kvt2): a *cross-tick* SentReplay re-probe returning NotFound now
            // ESCALATES the doc to RMR + node STOP (kvt2_confirm
            // SentNotFoundEscalated); the current alphabet does not drive that
            // cross-tick SentReplay drain, so this single-tick arm is unaffected.
            [WireResponse::Ack, WireResponse::NotFound, ..] => {
                let first = backlog[0];
                self.docs.insert(first, DocState::Sent);
                // spec §4 row 1 applies in the DRAIN lane too: the send-`Ack` is the acceptance
                // moment and the `NotFound` tail is the K4 empty quittance, so the peer took the
                // head document even though the quittance is lagging.
                self.peer_accepts(synth_unsigned_hash(first));
                ExpectedOutcome::Mutated(Mutation {
                    lnd: first,
                    doc_state: DocState::Sent,
                    seed_after: self.seed,
                    previous_hash,
                    code_consumed: None,
                    shift_state_after: Some(self.shift_state),
                })
            }
            // MAC-recovery (BadHashPrev) drain stays genuinely deferred (§7 #1).
            _ => ExpectedOutcome::Fault,
        }
    }

    /// **Re-sync (L3, Task 5).**  After a fault + recovery we do NOT predict the
    /// recovered state — recovery is a Phase-1 wildcard — we ADOPT the real DB
    /// state, so subsequent ops are differential-clean again from there.
    ///
    /// W6 slice 2 — every read is scoped to `self.fn_id`: the fleet topology is
    /// many FNs on one database, and an unscoped read would adopt the OTHER
    /// tenant's ledger/allocator/mode as this one's (the two ledgers' per-FN
    /// lnds collide in one map).  The seed is adopted STRUCTURALLY:
    /// `Some` iff the real `node_state` has a seed, else `None` — a synthetic
    /// per-tip-lnd placeholder, since the exact bytes are never compared (the
    /// differential is structural — advance-iff + chain-continuity vs the real
    /// tip, never `model.seed == real.seed` byte-for-byte).
    ///
    /// **U1 A1 funnel wrapper — `adopt_fault_deferred`** (was `resync_from_db`):
    /// the tagged home for the post-fault recovery adoption residue (the state
    /// the model deliberately does NOT predict across a crash-window).  The
    /// static-scan `model_db_access_is_funneled_through_tagged_wrappers`
    /// (invariant_scan.rs) forbids any raw DB read outside the tagged wrappers.
    pub async fn adopt_fault_deferred(&mut self, pool: &SqlitePool) {
        // docs ← the real ledger (lnd → state).
        let docs: Vec<(i64, DocState)> = sqlx::query_as::<_, (i64, prro::db::types::DbDocState)>(
            "SELECT lnd, state FROM fiscal_documents WHERE fiscal_number = ? ORDER BY lnd",
        )
        .bind(&self.fn_id)
        .fetch_all(pool)
        .await
        .unwrap()
        .into_iter()
        .map(|(lnd, s)| (lnd, s.0))
        .collect();
        self.docs = docs.into_iter().collect();
        // A.3 PR-C — re-derive the offline-origin set (offline_fiscal_no set):
        // needed by the D5-gate blocker predicate to tell an offline-ER (issued)
        // from an online-ER (blocker) after a fault re-sync.
        let offline_lnds: Vec<(i64,)> = sqlx::query_as(
            "SELECT lnd FROM fiscal_documents \
                 WHERE offline_fiscal_no IS NOT NULL AND fiscal_number = ?",
        )
        .bind(&self.fn_id)
        .fetch_all(pool)
        .await
        .unwrap();
        self.offline_origin_lnds = offline_lnds.into_iter().map(|(lnd,)| lnd).collect();
        let shift_lifecycle_lnds: Vec<(i64,)> = sqlx::query_as(
            "SELECT lnd FROM fiscal_documents \
             WHERE doc_type IN ('SHIFT_OPEN','SHIFT_CLOSE','Z_REPORT') AND fiscal_number = ?",
        )
        .bind(&self.fn_id)
        .fetch_all(pool)
        .await
        .unwrap();
        self.shift_lifecycle_lnds = shift_lifecycle_lnds.into_iter().map(|(lnd,)| lnd).collect();
        let shift_open_lnds: Vec<(i64,)> = sqlx::query_as(
            "SELECT lnd FROM fiscal_documents WHERE doc_type = 'SHIFT_OPEN' AND fiscal_number = ?",
        )
        .bind(&self.fn_id)
        .fetch_all(pool)
        .await
        .unwrap();
        self.shift_open_lnds = shift_open_lnds.into_iter().map(|(lnd,)| lnd).collect();
        // An opening nobody could sign opened no shift: the current one began earlier.
        let docs = &self.docs;
        self.shift_open_lnds
            .retain(|lnd| docs.get(lnd) != Some(&DocState::Aborted));
        // The documents a ruling put out of the chain, and the latest session's first document.
        let ruled_out: Vec<(i64,)> = sqlx::query_as(
            "SELECT lnd FROM fiscal_documents \
             WHERE chain_superseded_at IS NOT NULL AND fiscal_number = ?",
        )
        .bind(&self.fn_id)
        .fetch_all(pool)
        .await
        .unwrap();
        self.ruled_out_lnds = ruled_out.into_iter().map(|(lnd,)| lnd).collect();
        self.session_from_lnd = sqlx::query_scalar(
            "SELECT MIN(lnd) FROM fiscal_documents WHERE offline_session_id = \
               (SELECT offline_session_id FROM offline_sessions WHERE fiscal_number = ? \
                ORDER BY opened_at DESC, rowid DESC LIMIT 1)",
        )
        .bind(&self.fn_id)
        .fetch_one(pool)
        .await
        .unwrap();

        // mode / shift_state / next_lnd ← node_state.
        let (mode, shift_state, next_lnd): (NodeMode, ShiftState, i64) = sqlx::query_as::<
            _,
            (
                prro::db::types::DbNodeMode,
                prro::db::types::DbShiftState,
                i64,
            ),
        >(
            "SELECT mode, shift_state, next_lnd FROM node_state WHERE fiscal_number = ?",
        )
        .bind(&self.fn_id)
        .fetch_one(pool)
        .await
        .map(|(m, s, n)| (m.0, s.0, n))
        .unwrap();
        let shift_before = self.shift_state;
        self.mode = mode;
        self.shift_state = shift_state;
        self.next_lnd = next_lnd;
        // frt: the drain stop's evidence, adopted like the rest — the state its Critical row
        // recorded, when the newest Critical row about the current shift is the drain's stop and
        // the shift is still in manual reconciliation (a stop inside a fault window the model did
        // not predict is resumed by prod all the same).
        self.drain_stop_from = None;
        if shift_state == ShiftState::RequiresManualReconciliation {
            let newest: Option<(String, Option<String>)> = sqlx::query_as(
                "SELECT a.event_type, a.event_payload_json FROM audit_log a \
                 JOIN node_state n ON n.fiscal_number = ? \
                 WHERE a.entity_type = 'shift' AND a.severity = 'CRITICAL' \
                   AND a.entity_id = lower(hex(n.current_shift_id)) \
                 ORDER BY a.audit_id DESC LIMIT 1",
            )
            .bind(&self.fn_id)
            .fetch_optional(pool)
            .await
            .unwrap();
            if let Some((event, Some(payload))) = newest {
                if event == "OFFLINE_DRAIN_HALTED_ESCALATE_MANUAL" {
                    self.drain_stop_from = serde_json::from_str::<serde_json::Value>(&payload)
                        .ok()
                        .and_then(|v| {
                            v["current_shift_state"]
                                .as_str()
                                .and_then(ShiftState::from_sql_str)
                        });
                }
            }
        }
        // The register's detached shifts, oldest first (`shifts::detached_for_fn`'s two states and
        // "not the current one"), each with its closing document: a drain inside the window closed
        // them all, or stopped them all.
        let detached: Vec<(i64, prro::db::types::DbShiftState, String)> = sqlx::query_as(
            "SELECT COALESCE((SELECT MAX(fd.lnd) FROM fiscal_documents fd \
                               WHERE fd.shift_id = s.shift_id \
                                 AND fd.doc_type IN ('Z_REPORT', 'SHIFT_CLOSE') \
                                 AND fd.state NOT IN ('ABORTED', 'REJECTED', 'CANCELLED')), 0), \
                    s.state, COALESCE(s.opened_by_cashier_id, '') \
             FROM shifts s \
             WHERE s.fiscal_number = ?1 \
               AND s.state IN ('CLOSING_LOCAL_PENDING_DRAIN', 'REQUIRES_MANUAL_RECONCILIATION') \
               AND s.shift_id IS NOT \
                   (SELECT current_shift_id FROM node_state WHERE fiscal_number = ?1) \
             ORDER BY s.rowid",
        )
        .bind(&self.fn_id)
        .fetch_all(pool)
        .await
        .unwrap();
        self.detached = detached
            .into_iter()
            .map(|(closing_lnd, state, opener)| DetachedShift {
                closing_lnd,
                state: state.0,
                opener,
            })
            .collect();
        // STRUCTURAL seed: Some iff real Some (synthetic placeholder bytes) — read
        // through the tagged `read_seed_fixture` wrapper.  The synthetic per-lnd
        // placeholder must track the ACTUAL chain tip — the doc whose
        // `unsigned_xml_sha256` equals the real seed — NOT `max(lnd)`: a HELD /
        // non-issued `SENDING` doc (a BadHashPrev / UnknownStatus hold) can carry the
        // MAX lnd WITHOUT having advanced the seed, so `max(lnd)` would place the
        // placeholder on a doc the real chain tip has not reached.  When that held doc
        // is LATER issued (operator completion / drain), the real seed advances onto
        // its hash while the model already sat there → the op's real seed-advance
        // would spuriously read as "no model advance" (fuzzer online seed-advance
        // finding, task #18).
        //
        // bd `PRRO_GATE-01g` — the `max(lnd)` fallback RE-ARMED that exact trap.
        // The comment here used to end "fall back to max(lnd) only when the seed
        // matches no doc (e.g. a MacReseed rebase — generator-excluded)". That
        // premise was true when task #18 was written and STOPPED being true when the
        // generative `Replenish` symbol landed (bd hpc): a granted T=112 advances the
        // real seed to `sha256(request_xml)`, a NON-DOCUMENT value that matches no
        // row — so the lookup missed, the fallback aliased the placeholder onto
        // `max(lnd)` = the HELD doc, and the model was already sitting on the tip the
        // later completion would move to. Found generatively as
        // `[Replenish(Granted), SellWithClosedShift, OnlineShiftOpen([Superseded]),
        // Reboot, OperatorComplete(Accepted)]`; adjudicated PROD-RIGHT (prod's
        // completion-time advance is A.3 advance-at-SEND deferred until the
        // ambiguity resolves, and `invariant_scan` is clean at every boundary).
        //
        // A non-document real tip is one the model CANNOT compute (it builds no XML),
        // exactly like the `apply_replenish` advance that produced it — which is why
        // that advance is recorded structurally on a NEGATIVE ordinal. So the correct
        // adoption is to KEEP whatever structural marker the model already holds,
        // never to alias it onto a document ordinal.
        let real_seed = Self::read_seed_fixture(pool, &self.fn_id).await;
        let tip_lnd: Option<i64> = match &real_seed {
            Some(seed) => sqlx::query_scalar::<_, i64>(
                "SELECT lnd FROM fiscal_documents WHERE unsigned_xml_sha256 = ? \
                 AND fiscal_number = ? ORDER BY lnd DESC LIMIT 1",
            )
            .bind(&seed[..])
            .bind(&self.fn_id)
            .fetch_optional(pool)
            .await
            .unwrap(),
            None => None,
        };
        match (&real_seed, tip_lnd) {
            // The real tip IS a document — adopt its ordinal (task #18's rule).
            (Some(_), Some(lnd)) => self.seed = Some(synth_unsigned_hash(lnd)),
            // Real tip present but matching no document: NON-DOCUMENT (a T=112
            // replenish seed today; a MacReseed rebase later). Keep the structural
            // marker rather than inventing a document ordinal for it.
            (Some(_), None) => {}
            // No real seed at all → genesis.
            (None, _) => self.seed = None,
        }

        // spec §8.1 — re-derive every document's chain link, in the model's symbolic algebra.
        //
        // Reality stores real hashes; the model stores ordinals, so each link is projected through
        // the SAME document lookup the seed adoption above uses.  A link that names a row becomes
        // that row's ordinal; a link that names no row is a non-document tip (a T=112 replenish
        // seed, a rebase) and gets the reserved non-document ordinal — the CLASS is what any
        // consumer can act on, and inventing a document ordinal for it would be the exact aliasing
        // trap bd `PRRO_GATE-01g` cost us on the seed itself.  NULL is genesis.
        //
        // Without this, a document minted inside a fault window carries no recorded link, and a
        // later `NotAcceptedOffline` rewind would silently fall back to genesis.
        let doc_links: Vec<(i64, Option<Vec<u8>>)> = sqlx::query_as(
            "SELECT lnd, previous_hash FROM fiscal_documents WHERE fiscal_number = ?",
        )
        .bind(&self.fn_id)
        .fetch_all(pool)
        .await
        .unwrap();
        let issued_hashes: Vec<(Vec<u8>, i64)> = sqlx::query_as(
            "SELECT unsigned_xml_sha256, MAX(lnd) FROM fiscal_documents \
             WHERE unsigned_xml_sha256 IS NOT NULL AND fiscal_number = ? \
             GROUP BY unsigned_xml_sha256",
        )
        .bind(&self.fn_id)
        .fetch_all(pool)
        .await
        .unwrap();
        let by_hash: BTreeMap<Vec<u8>, i64> = issued_hashes.into_iter().collect();
        self.doc_prev = doc_links
            .into_iter()
            .map(|(lnd, prev)| {
                let sym = prev.map(|p| match by_hash.get(&p) {
                    Some(owner) => synth_unsigned_hash(*owner),
                    None => synth_unsigned_hash(ADOPTED_NON_DOC_ORDINAL),
                });
                (lnd, sym)
            })
            .collect();

        // offline session + codes ← real.  PRRO_GATE-91b: on the fuzzer's fixed clock two
        // sessions opened with no time between them carry the SAME `opened_at` — the newest is
        // the one inserted last (`rowid`).
        self.session = sqlx::query_scalar::<_, prro::db::types::DbOfflineSessionState>(
            "SELECT state FROM offline_sessions WHERE fiscal_number = ? \
             ORDER BY opened_at DESC, rowid DESC LIMIT 1",
        )
        .bind(&self.fn_id)
        .fetch_optional(pool)
        .await
        .unwrap()
        .map(|w| w.0);
        self.codes_issued = sqlx::query_scalar::<_, i64>(
            "SELECT COUNT(*) FROM offline_codes WHERE fiscal_number = ?",
        )
        .bind(&self.fn_id)
        .fetch_one(pool)
        .await
        .unwrap();
        self.codes_consumed = sqlx::query_scalar::<_, i64>(
            "SELECT COUNT(*) FROM offline_codes \
             WHERE consumed_at IS NOT NULL AND fiscal_number = ?",
        )
        .bind(&self.fn_id)
        .fetch_one(pool)
        .await
        .unwrap();
        // 2026-12-21 — an outstanding ambiguous code request the fault window settled is settled
        // for the model too; one that is still outstanding keeps the model's own symbols. Settled
        // means: a document accepted inside the window lifted it, or the START settled it with
        // its tip guard's own `lastChk` (item 4(d)). Processed at the start → the real seed is the
        // request's hash, a `T112_CONFIRMED_LATE` value no document carries — which the seed
        // re-derivation above kept on the old marker — so the model's seed is the request's
        // symbol, exactly where its own settling (`apply_replenish`) would have put it.
        if let Some(pending) = self.pending_t112 {
            let still_outstanding =
                prro::services::offline_sync::offline_code_replenish::outstanding_ambiguity(
                    pool,
                    &self.fn_id,
                )
                .await
                .unwrap()
                .is_some();
            if !still_outstanding {
                let confirmed_late_seed: bool = sqlx::query_scalar(
                    "SELECT EXISTS(SELECT 1 FROM node_state n \
                      WHERE n.fiscal_number = ?1 \
                        AND n.last_known_unsigned_xml_sha256 IS NOT NULL \
                        AND NOT EXISTS(SELECT 1 FROM fiscal_documents d \
                                        WHERE d.fiscal_number = ?1 \
                                          AND d.unsigned_xml_sha256 = n.last_known_unsigned_xml_sha256) \
                        AND EXISTS(SELECT 1 FROM chain_seed_transitions w \
                                    WHERE w.fiscal_number = ?1 \
                                      AND w.source = 'T112_CONFIRMED_LATE' \
                                      AND w.new_seed = n.last_known_unsigned_xml_sha256))",
                )
                .bind(&self.fn_id)
                .fetch_one(pool)
                .await
                .unwrap();
                if confirmed_late_seed {
                    self.seed = Some(pending.request);
                }
                self.pending_t112 = None;
            }
        }

        // B10 — re-derive the boundary-doc flags from the real ledger.  Without
        // this a crash+reboot over a session that already minted a DocType=9
        // BEGIN (e.g. `Crash(Sign), RepeatReboot`) left `session_has_begin` at
        // its `false` default, so a subsequent all-ACK `GoOnline` drain SKIPPED
        // the DocType=10 END-mint prediction while the real drain minted it →
        // `{1: Ack}` (model) vs `{1: Ack, 2: Ack}` (real).  The flags are derived
        // OBSERVABLY (presence of a boundary row in an ISSUED / non-terminal-
        // failed state), exactly as `docs` / `codes` are — mirroring the impl's
        // existence probe (`ensure_offline_session_begin`: OLA/SENT/KVT1/KVT2/ACK
        // count as present; ABORTED/REJECTED/CANCELLED/RMR free the slot).  A
        // still-in-flight boundary row (PREPARED/SIGNED/ENCRYPTED/SENDING) is
        // NOT yet "issued" and does not set the flag — boot-resume drives it and
        // the next fault re-sync re-reads it.  Inlined (not a helper) so the read
        // stays inside this tagged funnel wrapper (adoption-lint discipline).
        let issued_boundaries: Vec<(String,)> = sqlx::query_as(
            "SELECT doc_type FROM fiscal_documents \
             WHERE doc_type IN ('OFFLINE_SESSION_BEGIN', 'OFFLINE_SESSION_END') \
               AND state IN ('OFFLINE_LOCAL_ACK', 'SENT', 'KVT1', 'KVT2', 'ACK') \
               AND fiscal_number = ?",
        )
        .bind(&self.fn_id)
        .fetch_all(pool)
        .await
        .unwrap();
        self.session_has_begin = issued_boundaries
            .iter()
            .any(|(dt,)| dt == "OFFLINE_SESSION_BEGIN");
        self.session_has_end = issued_boundaries
            .iter()
            .any(|(dt,)| dt == "OFFLINE_SESSION_END");
        self.end_refused = sqlx::query_scalar::<_, i64>(REFUSED_END)
            .bind(&self.fn_id)
            .fetch_optional(pool)
            .await
            .unwrap()
            .is_some();

        // L6 — the drawer ← the real ledger.  A crash-completed offline sell /
        // return / service-io issues a real cash-moving doc the model does NOT
        // predict across the crash window (it is a Fault op, adopted not
        // predicted); without this the model's drawer drifts from reality, and a
        // subsequent Op::XReport snapshot check would spuriously RED (real cash
        // reflects the crash-completed doc; model still at its pre-fault value).
        // Adopt reality's cash — same discipline as docs / codes / seed above —
        // via the prod SSOT `cash_on_hand_for_fn`.  For a NON-fault X-report the
        // model still DERIVES cash INDEPENDENTLY from its own per-doc legs, so the
        // snapshot check retains its teeth there.
        //
        // bd PRRO_GATE-6hl: adoption moves the OPENING ANCHOR, it does not overwrite an
        // accumulator — the per-doc legs the model already holds stay live, so a
        // post-adoption state edge (a doc leaving or entering the counted set) still moves
        // the drawer.  `docs` is adopted ABOVE, so the legs are re-classified against
        // reality's states before the anchor is solved for.
        // W6 slice 2 — the drawer's FN is the MODEL's identity, not an arbitrary
        // `node_state LIMIT 1` row (with two tenants that read handed one FN's drawer
        // to the other's model).
        let fiscal_number: String = self.fn_id.clone();
        // The cross-shift carry of a shift the window CLOSED by its own closing document (the
        // night's find of 2026-12-23, `harness_carry_seeded` seed `cc a032d458…1772`): the held
        // resolver's acceptance of a held Z (edge 10 `Closing → Closed`), or a drain the model
        // does not predict delivering an offline one (edge 13). Production stores the closing
        // drawer on exactly these two edges (`shift::transition::closes_by_closing_document`) and
        // the next shift opens on it; the model's own closes do the same (`apply_online_z_report`,
        // `apply_operator_complete`, `drain_backlog`), a window's did not, and the next shift
        // opened on the older carry. Taken HERE, before the legs are re-scoped to an open shift
        // that is no longer there: the drawer is the model's OWN (its anchor and legs, counted by
        // the states adopted above) — of reality only the fact of the close is read, from the
        // shift's ROW (an orphan the start quarantined leaves the projection CLOSED with no
        // closed shift behind it). A shift the fixture force-closed is `Closed` in the model
        // before any window, and hands on nothing here, as in production.
        if matches!(
            shift_before,
            ShiftState::Closing | ShiftState::ClosingLocalPendingDrain
        ) {
            let closed: bool = sqlx::query_scalar(
                "SELECT EXISTS(SELECT 1 FROM node_state ns \
                   JOIN shifts s ON s.shift_id = ns.current_shift_id \
                   WHERE ns.fiscal_number = ? AND s.state = 'CLOSED')",
            )
            .bind(&fiscal_number)
            .fetch_one(pool)
            .await
            .unwrap();
            if closed {
                self.carry_cash_kop = self.cash_on_hand();
            }
        }
        // bd PRRO_GATE-6hl — the legs' SHIFT SCOPE is adopted too, not just their states.
        //
        // The model normally scopes them itself: a shift-open clears `cash_by_lnd`, mirroring
        // prod's per-`shift_id` aggregates.  That self-scoping is exactly what a Fault window
        // can invalidate — reality may have closed one shift and opened another with no model
        // prediction in between, leaving a PRIOR shift's legs in the map to be re-counted, or
        // to move the drawer on a later state edge, in a shift they do not belong to.  Adopting
        // the scope from the ledger completes the funnel: `docs`, `offline_origin_lnds`,
        // `shift_lifecycle_lnds`, codes, seed and the session flags above are ALL re-derived
        // from reality here, and the legs' membership was the one thing that was not.
        //
        // The shift predicate is `cash_on_hand_for_fn`'s verbatim (`cash_ledger.rs`): the shift
        // `node_state.current_shift_id` points at, excluding the four states that mean "not an
        // open drawer".  No open shift ⇒ EMPTY scope ⇒ every leg drops and the anchor absorbs
        // reality's 0 — which is what that read returns.  On every trajectory the current
        // alphabet can produce this is a NO-OP (Crash / Reboot open no shift, and there is no
        // auto-Z symbol), so it hardens a case rather than changing a reachable one.
        //
        // A shift in manual reconciliation keeps its legs: a ruling may return it, its drawer
        // whole (a drain stopped inside a window — bd `PRRO_GATE-ljsc`, an answer that cannot be
        // used). Until then `drawer_as_read` says 0, as production does.
        let in_scope: Vec<(i64, prro::db::types::DbDocType)> = sqlx::query_as(
            "SELECT fd.lnd, fd.doc_type FROM fiscal_documents fd \
             JOIN shifts s ON s.shift_id = fd.shift_id \
             JOIN node_state ns ON ns.current_shift_id = s.shift_id \
             WHERE ns.fiscal_number = ? \
               AND s.state NOT IN ('CLOSED','ERROR','CREATED')",
        )
        .bind(&fiscal_number)
        .fetch_all(pool)
        .await
        .unwrap();
        let in_scope: BTreeMap<i64, DocType> = in_scope
            .into_iter()
            .map(|(lnd, doc_type)| (lnd, doc_type.0))
            .collect();
        self.cash_by_lnd.retain(|lnd, _| in_scope.contains_key(lnd));
        // A document MINTED inside the fault window gets its leg here — the model's mint rule
        // (`cash_leg_of`), applied to the one mint it did not predict.  The legs are "recorded AT
        // MINT regardless of the landing state", and a Fault op mints rows the model never saw:
        // without this the window's doc rests leg-less, and a LATER edge into the counted set has
        // nothing to bring into the drawer.  Found by both capstones right after fuzzer slice 2
        // (#456), shrunk to `[Crash(Send), Reboot, OperatorComplete(Accepted), XReport]`: the start
        // turns the crash into a PENDING_APPLY hold, `Accepted` CAS's the doc `Sending → Sent` with
        // the server fiscal number stamped, prod counts its 15_000 (issued money) and the model, with
        // no leg, said 0.  Adjudicated PROD-RIGHT.  `or_insert`: a leg the model recorded at its OWN
        // mint is never overwritten — only the gap the window left is filled.  A window-minted doc
        // that already counts (a `Crash(OfflineAck)` sell) is no longer absorbed into the opening
        // anchor below but carried as its own leg, so a later edge OUT of the counted set moves the
        // drawer too — not observable in today's alphabet: the only such edge, the drain reject that
        // ends in a cohort cancel, escalates the shift to RMR and closes the drawer to every reader.
        for (lnd, doc_type) in &in_scope {
            if let Some(leg) = Self::cash_leg_of(*doc_type) {
                self.cash_by_lnd.entry(*lnd).or_insert(leg);
            }
        }
        // Paid receipts — the Z form rows follow the drawer legs: same scope, and a receipt
        // minted inside the fault window (always a fixture receipt — no fault op mints a paid
        // one, and none mints a rounded one) gets the fixture's row.
        self.rounding_by_lnd
            .retain(|lnd, _| in_scope.contains_key(lnd));
        self.forms_by_lnd
            .retain(|lnd, _| in_scope.contains_key(lnd));
        for (lnd, doc_type) in &in_scope {
            let is_return = match doc_type {
                DocType::Sell => false,
                DocType::Return => true,
                _ => continue,
            };
            self.forms_by_lnd
                .entry(*lnd)
                .or_insert_with(|| ReceiptMoney::fixture(is_return).forms);
        }
        if shift_state == ShiftState::RequiresManualReconciliation {
            // No drawer to read: the anchor is the opening its row keeps.
            self.opening_cash_kop = sqlx::query_scalar(
                "SELECT COALESCE((SELECT s.cash_balance_kop FROM shifts s \
                   JOIN node_state ns ON ns.current_shift_id = s.shift_id \
                   WHERE ns.fiscal_number = ?), 0)",
            )
            .bind(&fiscal_number)
            .fetch_one(pool)
            .await
            .unwrap();
        } else {
            let real_cash = prro::services::cash_ledger::cash_on_hand_for_fn(pool, &fiscal_number)
                .await
                .unwrap();
            self.adopt_cash(real_cash);
        }
        // held_reservation is synced by the harness after every op (`sync_held_reservation`), so it
        // is NOT re-derived here — adopt covers docs/mode/session/seed/cash only.
    }

    /// CS-3 operator-completion (1b) — RE-SYNC the reality-tracked hold PRECONDITION from the real
    /// `delivery_reservation` table: `Some((held_lnd, online_origin))` for the FN's `PENDING_APPLY`
    /// reservation (the fence enforces ≤1), else `None`.  `online_origin` mirrors prod's completion
    /// origin cross-check (`delivery_reservation.rs:1343` — `offline_fiscal_no IS NULL`).  The harness
    /// calls this after EVERY op so `held_reservation` reflects reality entering the next op (a drain
    /// can create a hold the pure model does not predict); the release OUTCOME stays independent.
    pub async fn sync_held_reservation(&mut self, pool: &SqlitePool) {
        let held_end = crate::interp::held_end(pool, &self.fn_id).await;
        self.held_reservation =
            sqlx::query_as::<_, (i64, Option<i64>, prro::db::types::DbDocType)>(
                "SELECT fd.lnd, fd.offline_fiscal_no, fd.doc_type FROM delivery_reservation dr \
             JOIN fiscal_documents fd \
               ON fd.document_id = dr.document_id AND fd.fiscal_number = dr.fiscal_number \
             WHERE dr.apply_state = 'PENDING_APPLY' AND dr.fiscal_number = ? LIMIT 1",
            )
            .bind(&self.fn_id)
            .fetch_optional(pool)
            .await
            .unwrap()
            .map(|(lnd, offline_fiscal_no, doc_type)| {
                (
                    lnd,
                    offline_fiscal_no.is_none(),
                    doc_type.0,
                    held_end == Some(true),
                )
            });
        let marked = |what: &str| {
            format!(
                "EXISTS(SELECT 1 FROM audit_log a WHERE {what} \
                 AND a.entity_type = 'delivery_reservation' \
                 AND a.entity_id = lower(hex(dr.reservation_id)))"
            )
        };
        let marks: Option<(bool, bool, bool)> = sqlx::query_as(&format!(
            "SELECT 1, \
                    EXISTS(SELECT 1 FROM audit_log a \
                     WHERE a.event_type = 'BOOT_LEDGER_WITHOUT_NODE_STATE_RESERVATION_RESTORED' \
                       AND a.entity_id = dr.fiscal_number \
                       AND json_extract(a.event_payload_json, '$.restored_reservation_id') = \
                           lower(hex(dr.reservation_id))), \
                    {} OR {} {} AND dr.fiscal_number = ? LIMIT 1",
            marked("a.event_type = 'HELD_NEEDS_A_PERSON'"),
            marked(
                "a.event_type = 'HELD_RESEND_RESULT' \
                 AND json_extract(a.event_payload_json, '$.verdict') = 'Refused'"
            ),
            prro::db::repositories::delivery_reservation::HELD_TRANSIENT_HOLD_FROM_WHERE,
        ))
        .bind(&self.fn_id)
        .fetch_optional(pool)
        .await
        .expect("read the resting hold's marks");
        self.hold_marks = marks.map_or_else(HoldMarks::default, |(_, rebuilt, person)| HoldMarks {
            outcome_unknown: true,
            rebuilt_by_a_start: rebuilt,
            left_to_a_person: person,
            is_the_sessions_end: held_end.is_some(),
        });
    }

    /// CS-3 S7-2 — RE-SYNC `fence_active` from the real `delivery_reservation` table, using
    /// **production's own** `ACTIVE_FENCE_STATE_PREDICATE` const rather than a hand-copied predicate.
    ///
    /// Reusing the const is deliberate: a duplicated predicate here could silently drift from the one
    /// `fn_fence_active_tx` actually enforces, and the model would then mispredict every fenced op
    /// forever. The const itself is not trusted blindly — `fence_predicate_byte_identity`
    /// (`tests/fn_fence_active.rs`) pins it byte-for-byte against the migration 035 index + trigger,
    /// so drift fails CI there, at the right layer.
    ///
    /// FN-scoped (W6 slice 2): the fleet topology is many FNs on one database, and one tenant's
    /// fence must not fence another — the partial-unique index guarantees ≤1 active row PER FN.
    pub async fn sync_fence_active(&mut self, pool: &SqlitePool) {
        let pred = prro::db::repositories::delivery_reservation::ACTIVE_FENCE_STATE_PREDICATE;
        let active: i64 = sqlx::query_scalar(&format!(
            "SELECT EXISTS(SELECT 1 FROM delivery_reservation \
             WHERE fiscal_number = ? AND ({pred}))"
        ))
        .bind(&self.fn_id)
        .fetch_one(pool)
        .await
        .unwrap();
        self.fence_active = active == 1;
    }

    /// **U1 A1 funnel wrapper — `read_seed_fixture`.**  The tagged primitive for
    /// reading the persisted MAC-seed presence
    /// (`node_state.last_known_unsigned_xml_sha256`) the model grounds on.  The
    /// value is adopted STRUCTURALLY (`Some`/`None`) — the exact bytes are never
    /// compared (the differential is structural: advance-iff + chain-continuity).
    async fn read_seed_fixture(pool: &SqlitePool, fn_id: &str) -> Option<Vec<u8>> {
        sqlx::query_scalar::<_, Option<Vec<u8>>>(
            "SELECT last_known_unsigned_xml_sha256 FROM node_state WHERE fiscal_number = ?",
        )
        .bind(fn_id)
        .fetch_one(pool)
        .await
        .unwrap()
    }

    /// Adopt ONLY the precondition state (mode / shift_state / active session)
    /// from the real DB after a NON-fault op — keeping the PREDICTED ledger
    /// (docs / seed / next_lnd / codes) for the differential.  Transition seams
    /// (go_online / drain / the force-ops) set mode/shift/session in ways the
    /// pure model need not perfectly predict; the LEDGER is what the differential
    /// checks, and the mode/shift mirror integrity is checked by the scan.  This
    /// keeps the NEXT op dispatching from the real precondition state.
    pub async fn adopt_precondition(&mut self, pool: &SqlitePool) {
        let (mode, shift_state): (NodeMode, ShiftState) =
            sqlx::query_as::<_, (prro::db::types::DbNodeMode, prro::db::types::DbShiftState)>(
                "SELECT mode, shift_state FROM node_state WHERE fiscal_number = ?",
            )
            .bind(&self.fn_id)
            .fetch_one(pool)
            .await
            .map(|(m, s)| (m.0, s.0))
            .unwrap();
        self.mode = mode;
        self.shift_state = shift_state;
        // frt: a shift out of manual reconciliation carries no stop's evidence.
        if shift_state != ShiftState::RequiresManualReconciliation {
            self.drain_stop_from = None;
        }
        // The ACTIVE (OPEN / DRAINING) session — the one a sell / drain
        // dispatches on (matches `current_open_or_draining_session`).
        //
        // X2: deterministic `ORDER BY` + single-active-session guard.
        // `ux_offline_active` guarantees ≤1 active session, so this assert never
        // fires on a clean DB — it is a defense-in-depth sentinel (a >1-active
        // breach would otherwise be silently masked by the bare `LIMIT 1` picking
        // an arbitrary row).
        let active_states: Vec<OfflineSessionState> =
            sqlx::query_scalar::<_, prro::db::types::DbOfflineSessionState>(
                "SELECT state FROM offline_sessions \
                 WHERE state IN ('OPEN', 'DRAINING') AND fiscal_number = ? \
                 ORDER BY opened_at DESC, offline_session_id",
            )
            .bind(&self.fn_id)
            .fetch_all(pool)
            .await
            .unwrap()
            .into_iter()
            .map(|w| w.0)
            .collect();
        assert!(
            active_states.len() <= 1,
            "X2: multiple active OPEN/DRAINING offline sessions during precondition \
             resync (single-active-session invariant breach): {active_states:?}"
        );
        self.session = active_states.into_iter().next();
    }
}

/// Deterministic synthetic `unsigned_xml_sha256` for the doc at `lnd`.  The pure
/// model cannot compute the real sha256 (no XML / crypto), so it assigns a
/// per-lnd-distinct value; the Task 2 / 4 interpreter reconciles model ↔ real.
/// What the chain-continuity oracle needs is distinctness + determinism — both
/// hold.
fn synth_unsigned_hash(lnd: i64) -> [u8; 32] {
    let mut h = [0u8; 32];
    h[..8].copy_from_slice(&lnd.to_be_bytes());
    h
}

/// Peer-tip axis PHASE C (spec §8.1) — the reserved ordinal a chain link adopted from the ledger
/// gets when it names NO document (a T=112 replenish seed, a rebase).
///
/// Negative, so [`model_tip_class`] reads it as `NonDoc`; `i64::MIN` specifically, so it can never
/// collide with the `-codes_issued - 1` ordinals `apply_replenish` mints for tips the model DID
/// predict.  The model cannot recover WHICH non-document value reality holds — it builds no XML —
/// and must not pretend otherwise; the class is the honest ceiling.
const ADOPTED_NON_DOC_ORDINAL: i64 = i64::MIN;

/// Peer-tip axis PHASE D — the base of the ordinal namespace for tips only the PEER holds, minted by
/// an AMBIGUOUS T=112 (bd `PRRO_GATE-2ds`).
///
/// Negative (so [`model_tip_class`] reads `NonDoc`) and far from both neighbours: the granted-
/// replenish ordinals march down from `-1`, and [`ADOPTED_NON_DOC_ORDINAL`] sits at `i64::MIN`.
/// Separate namespaces are what make aliasing impossible rather than merely unlikely — a peer tip
/// that accidentally equalled one of ours would read as agreement, which is the one wrong answer
/// this axis must never give.
const AMBIGUOUS_T112_BASE: i64 = -1_000_000;

/// Peer-tip axis PHASE C (spec §8) — the STRUCTURAL class of a model-symbolic MAC tip.
///
/// The model never holds a real hash (it builds no XML); it holds `synth_unsigned_hash(ordinal)`
/// placeholders and, from phase C on, opaque constants copied verbatim from the wire vocabulary.
/// Decoding is therefore TOTAL and injective by construction: a placeholder carries its ordinal
/// big-endian in the leading 8 bytes with the remaining 24 zero, so a NON-NEGATIVE ordinal names a
/// document, a NEGATIVE one names the non-document T=112 seed (`apply_replenish`), and a value that
/// is not a placeholder at all is some other non-document tip.
///
/// This is what makes the model's tip ASSERTABLE rather than merely conventional.  Before phase C
/// the differential only ever asked "did the seed CHANGE"; `run_harness` now also asks "does the
/// model's tip name the same thing reality's names", against
/// [`crate::interp::FuzzCtx::real_tip_class`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ModelTipClass {
    /// The model holds no tip — genesis.
    Genesis,
    /// The model's tip is the document minted at this ordinal.
    Doc(i64),
    /// The model's tip is a NON-document value (the T=112 replenish seed, or an opaque
    /// peer-declared constant).
    NonDoc,
}

/// Decode a model-symbolic tip into its [`ModelTipClass`].  See that type for why this is total.
pub fn model_tip_class(seed: Option<[u8; 32]>) -> ModelTipClass {
    let Some(sym) = seed else {
        return ModelTipClass::Genesis;
    };
    // Not a `synth_unsigned_hash` placeholder at all (the trailing 24 bytes are zero for every
    // ordinal) → an opaque wire value, which by construction names no document.
    if sym[8..].iter().any(|b| *b != 0) {
        return ModelTipClass::NonDoc;
    }
    let ordinal = i64::from_be_bytes(sym[..8].try_into().expect("8 bytes of a 32-byte symbol"));
    if ordinal >= 0 {
        ModelTipClass::Doc(ordinal)
    } else {
        ModelTipClass::NonDoc
    }
}

/// CS-3 operator-completion (1b) — map the `ReleasedWitness` DB-text `node_mode` back to the model's
/// `NodeMode` so a release un-halts the model consistently with the DB.  Never `StopMode`.
fn node_mode_from_str(mode: &str) -> NodeMode {
    match mode {
        "ONLINE" => NodeMode::Online,
        "GOING_ONLINE" => NodeMode::GoingOnline,
        "BLOCKED" => NodeMode::Blocked,
        other => panic!("released_witness produced an unexpected node_mode {other:?}"),
    }
}

/// Peer-tip axis PHASE C (spec §4 rows 1-4) — what ONE online document send does to the PEER's tip.
///
/// Deliberately a SEPARATE function from [`online_outcome_state`], which answers what the same send
/// does to OUR document. The two part company exactly on the held leaves, and that is the whole
/// content of the axis: `online_outcome_state` collapses `BadHashPrev`, `Superseded` and
/// `UnknownStatus` into one `Sending`, because from the document's point of view they are one
/// outcome (a recorded hold). From the PEER's point of view they are three different things — one
/// where it declared its tip, one where it refused, and one where nobody can say.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PeerEffect {
    /// An accepting reply — the peer took the document and its tip becomes that document's hash.
    /// `[Ack, NotFound]` counts: the send-`Ack` IS the acceptance moment, and the `NotFound` tail is
    /// the K4 empty quittance ("accepted, quittance lagging"), so the peer HAS taken it.
    Advance,
    /// A parsed business reject — the peer looked at the document and refused it. Its tip holds and
    /// the chains still agree.
    Hold,
    /// `-12 ERROR_BAD_HASH_PREV` — the peer NAMED its own tip in the `store` field. From here on
    /// everything is ordinary axis behaviour against a tip we now know.
    Declared,
    /// Anything else after `CALL_STARTED`: no trusted envelope came back, so whether the peer took
    /// the document is unknowable. Phase C-2's `Took`/`NotTook` leaf is what will decide it.
    Unknown,
}

/// Spec §4 rows 1-4, keyed on the wire script's leading leaf.  See [`PeerEffect`].
fn online_peer_effect(script: &DpsScript) -> PeerEffect {
    match script.0.as_slice() {
        [WireResponse::Ack, ..] => PeerEffect::Advance,
        [WireResponse::Reject | WireResponse::NotRegistered, ..] => PeerEffect::Hold,
        [WireResponse::BadHashPrev, ..] => PeerEffect::Declared,
        // PHASE C-2 — the held leaf that NAMES what the peer did. Same client-side outcome as
        // `Superseded` (a recorded hold), but the model no longer has to state ignorance: the
        // generator chose the peer's branch, so the mirror keeps asserting straight through the
        // hold. This is the arm that narrows the `peer_unknown` gate.
        [WireResponse::HeldWithPeer(PeerTruth::Took), ..] => PeerEffect::Advance,
        [WireResponse::HeldWithPeer(PeerTruth::NotTook), ..] => PeerEffect::Hold,
        // Lost answer (audit row 10) — the same two worlds, behind a transport error.
        [WireResponse::LostWithPeer(PeerTruth::Took), ..] => PeerEffect::Advance,
        [WireResponse::LostWithPeer(PeerTruth::NotTook), ..] => PeerEffect::Hold,
        // Superseded / UnknownStatus / Timeout — and the EMPTY script, which is how
        // `predict_crash_completed_sell` reaches this code. An empty script never makes a wire call
        // at all, so it is not really "unknown" so much as "no event"; it is routed here anyway
        // because the only caller that passes one is the OFFLINE arm, which never consults this
        // function. Should that ever change, `Unknown` fails safe (the harness stops comparing)
        // where `Hold` would silently assert a peer state nobody established.
        _ => PeerEffect::Unknown,
    }
}

/// Online-lane outcome state from the wire script.  The happy `AckPath`
/// (send -> Ack, last -> Ack) finalizes to ACK; a leading reject -> REJECTED;
/// send-Ack-then-lastChk-NotFound holds at SENT (probe-pending, K4) — which,
/// post-A.3, DOES advance the seed (SENT crosses the SEND boundary; see
/// `online_origin_advances_seed`).  Only a pre-SEND terminal (Rejected /
/// ErrorRetryable, no sfn) does NOT advance (online issues at SEND — advance-at-
/// SEND, A.3).  The precise non-happy terminal states are asserted / refined by
/// the Task 4 differential against the real seam.
fn online_outcome_state(script: &DpsScript) -> DocState {
    match script.0.as_slice() {
        [WireResponse::Ack, WireResponse::Ack, ..] => DocState::Ack,
        [WireResponse::Reject | WireResponse::NotRegistered, ..] => DocState::Rejected,
        [WireResponse::Ack, WireResponse::NotFound, ..] => DocState::Sent,
        // CS-3 S7-1: every other (ambiguous / transient / Superseded / escalate) online outcome
        // after CALL_STARTED is a recorded HOLD — the doc rests SENDING under a PENDING_APPLY
        // reservation (node → STOP_MODE), NOT auto-retryable ErrorRetryable. The doc-target CAS is
        // deferred to the APPLY orchestration and never runs on a held outcome.
        _ => DocState::Sending,
    }
}

/// The INDEPENDENT model-side mirror of the durable `delivery_reservation` witness that a HELD
/// online outcome persists — the CS-3 Slice E delivery-axis contract, as DB-TEXT literals.
///
/// These strings are hardcoded from the SPEC (the Slice E directed pin
/// `directed_unknown_status_probe.rs` + migration 038), **NOT** read from production `classify()` /
/// `routing_for_indeterminate()` / the production routing table.  That independence is the whole
/// point: if a prod regression flips the persisted `routing_class` back to `TransientRetry`, the
/// oracle sees the model still predicting `ProbeRequired` and REDs — a real finding to adjudicate,
/// never silently tuned to match prod.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HeldWitness {
    pub submission_certainty: &'static str,
    pub response_provenance: &'static str,
    pub routing_class: &'static str,
    pub node_effect: &'static str,
    pub evidence_kind: &'static str,
    pub evidence_code: Option<i64>,
    pub apply_state: &'static str,
    pub node_mode: &'static str,
    pub fence_held: bool,
}

/// The independent delivery-axis prediction for a HELD online wire outcome, keyed on the wire
/// `script`'s leaf.  Returns `Some(HeldWitness)` for the leaves whose held-reservation contract this
/// model encodes, `None` otherwise (the oracle then skips the axis-check for that leaf — a DOCUMENTED
/// coverage boundary, not a silent pass).
///
/// Increment 1 covers the **`UnknownStatus`** leaf (the Slice E `ProbeRequired` surface — a parsed
/// DPS envelope with an unnamed non-zero status).  Other held leaves (`Superseded` →
/// `ServerFiscalIdMismatch`/`WrapperBug`, `BadHashPrev`) are deliberately `None` here pending a
/// follow-up increment that encodes their (distinct) axis tuple; leaving them `None` is honest —
/// the model does not yet claim their contract, so it must not assert it.
pub fn online_held_witness(script: &DpsScript) -> Option<HeldWitness> {
    match script.0.as_slice() {
        // A parsed envelope carrying an unnamed non-zero status → SubmittedUnknown / ProbeRequired
        // HELD: the doc rests SENDING, the reservation stays PENDING_APPLY (apply did NOT
        // auto-release), the node halts STOP_MODE, and the FN fence pointer is still SET.  The raw
        // status `code` is preserved verbatim in `evidence_code`.
        [WireResponse::UnknownStatus(code), ..] => Some(HeldWitness {
            submission_certainty: "SUBMITTED_UNKNOWN",
            response_provenance: "PARSED_DPS_ENVELOPE",
            routing_class: "ProbeRequired",
            node_effect: "ProbeRequired",
            evidence_kind: "UnknownStatus",
            evidence_code: Some(*code as i64),
            apply_state: "PENDING_APPLY",
            node_mode: "STOP_MODE",
            fence_held: true,
        }),
        // Superseded (server fiscal-id mismatch → `DpsError::ServerFiscalIdMismatch`): the
        // DURABLE persisted class is `TransientRetry` / `NoNodeEffect`.  TWO prod classifiers
        // disagree on this input, and the model deliberately encodes the one that OWNS the
        // persisted reservation: the modern `classify_started` maps the NoResponse cause
        // (`CallFailedWithoutTrustedDpsEnvelope`) to `TransientRetry` (delivery/mod.rs) and is the
        // sole writer of `record_outcome`; the legacy `error_routing`'s `WrapperBug`/`ErrorRetryable`
        // (error_routing.rs:413) is a DIAGNOSTIC OVERLAY that feeds only the return value / audit,
        // NEVER the durable reservation.  Encoding the overlay would be the classic green-but-unsound
        // trap.  It still HOLDS: SENDING under PENDING_APPLY + STOP_MODE + fence.  `node_effect ==
        // NoNodeEffect` while `node_mode == STOP_MODE` is REAL prod — the halt comes from the HELD
        // record, not the classifier's node-effect axis.
        // Lost answer (audit row 10): a transport error after the call started is the same
        // no-trusted-envelope cause as the mismatch above — `TransientRetry`, the class the held
        // resolver (#502) acts on.
        [WireResponse::Superseded | WireResponse::LostWithPeer(_), ..] => Some(HeldWitness {
            submission_certainty: "SUBMITTED_UNKNOWN",
            response_provenance: "NO_RESPONSE",
            routing_class: "TransientRetry",
            node_effect: "NoNodeEffect",
            evidence_kind: "NoResponse",
            evidence_code: None,
            apply_state: "PENDING_APPLY",
            node_mode: "STOP_MODE",
            fence_held: true,
        }),
        // BadHashPrev (a bad previous-hash chain link): a PARSED DPS reject routed to the MAC-recovery
        // class — `MacRecovery` / `MacReseedPending` (the operator supplies a corrected seed, `-12`).
        // Held: SENDING under PENDING_APPLY + STOP_MODE + fence. `evidence_code` is a verdict/digest,
        // not a raw integer → None.
        [WireResponse::BadHashPrev, ..] => Some(HeldWitness {
            submission_certainty: "SUBMITTED",
            response_provenance: "PARSED_DPS_ENVELOPE",
            routing_class: "MacRecovery",
            node_effect: "MacReseedPending",
            evidence_kind: "Rejected",
            evidence_code: None,
            apply_state: "PENDING_APPLY",
            node_mode: "STOP_MODE",
            fence_held: true,
        }),
        _ => None,
    }
}

/// The ORIGIN-KEYED held-witness prediction for a HELD wire outcome observed on the **OFFLINE
/// drain** lane (`backlog_drain::drain` re-driving an offline-issued backlog doc), keyed on the wire
/// `script`'s leaf.  The offline lane runs the SAME production delivery classifier as an online send
/// (same `submission_certainty` / `response_provenance` / `routing_class` / `node_effect` /
/// `evidence_*` axes), so for every leaf EXCEPT `[Reject]` the durable held tuple is identical to
/// [`online_held_witness`] and this delegates to it.  The **`[Reject]` leaf is the one genuine
/// origin divergence** — hence a separate function rather than a shared one.
///
/// **`[Reject]` origin divergence (empirically grounded, probe 2026-07-24):**
///   - ONLINE `[Reject]`: the reject is APPLIED at SEND → the doc rests `REJECTED` (a non-issued
///     row, D2 pin — the seed is NOT advanced), the reservation is `APPLIED`, the fence is CLEAR,
///     the node stays `ONLINE`.  Nothing is held → [`online_held_witness`] correctly returns `None`.
///   - OFFLINE-drain `[Reject]`: the backlog doc has already crossed the local-commit threshold
///     (it rests `OFFLINE_LOCAL_ACK`), so a reject can NOT roll it back to `REJECTED`.  The drain
///     instead HOLDS it: the doc rests `SENDING` under a `PENDING_APPLY` reservation, the node halts
///     `STOP_MODE`, the FN fence pointer is SET, and the shift escalates to
///     `RequiresManualReconciliation` (the confirmed primary W9b manual-recon surface — CLAUDE.md
///     §16.7 trigger family 1, edges 6/14).  The classifier axes are byte-identical to the online
///     reject (`SUBMITTED` / `PARSED_DPS_ENVELOPE` / `TerminalReject` / `Rejected`); the divergence
///     is purely in the APPLY decision — `apply_state` (`PENDING_APPLY` vs `APPLIED`), `node_mode`
///     (`STOP_MODE` vs `ONLINE`), and `fence_held` (`true` vs `false`).
///
/// These strings are hardcoded from the empirical probe + the CLAUDE.md persistence contract, NOT
/// read from production `classify()` / the routing table — the same independence discipline as
/// [`online_held_witness`].
///
/// `[Ack, NotFound]` is NOT listed: the probe confirmed it RELEASES at SEND on BOTH origins
/// (`APPLIED` reservation, doc `SENT`, fence clear — the send Ack is the issuance moment, the
/// `NotFound` lastChk merely defers the KVT quittance), so it correctly delegates to
/// [`online_held_witness`]'s `None` — a VERIFIED non-divergence, not a coverage gap.
pub fn offline_held_witness(script: &DpsScript) -> Option<HeldWitness> {
    match script.0.as_slice() {
        [WireResponse::Reject, ..] => Some(HeldWitness {
            submission_certainty: "SUBMITTED",
            response_provenance: "PARSED_DPS_ENVELOPE",
            routing_class: "TerminalReject",
            node_effect: "NoNodeEffect",
            evidence_kind: "Rejected",
            evidence_code: None,
            apply_state: "PENDING_APPLY",
            node_mode: "STOP_MODE",
            fence_held: true,
        }),
        // "Not registered": the same hold under the class of its own.
        [WireResponse::NotRegistered, ..] => Some(HeldWitness {
            submission_certainty: "SUBMITTED",
            response_provenance: "PARSED_DPS_ENVELOPE",
            routing_class: "FnConfigError",
            node_effect: "FnConfigError",
            evidence_kind: "Rejected",
            evidence_code: None,
            apply_state: "PENDING_APPLY",
            node_mode: "STOP_MODE",
            fence_held: true,
        }),
        // Every other leaf holds (or releases) identically on the offline lane.
        _ => online_held_witness(script),
    }
}

/// The INDEPENDENT model-side mirror of the durable witness AFTER a legal operator completion
/// releases a HELD reservation — the CS-3 eternal-BRICK contract, as DB-TEXT literals.  Encoded
/// from the SPEC (the completion effect matrix in `delivery_reservation.rs` completion +
/// `resolve_operator_pending`), NOT read from production.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReleasedWitness {
    pub apply_state: &'static str,
    pub node_mode: &'static str,
    pub fence_held: bool,
    pub doc_state: &'static str,
}

/// The independent prediction of a legal operator completion — `Some(ReleasedWitness)` if the
/// resolution RELEASES the hold, `None` if prod REFUSES it (an origin cross-check contradiction —
/// the model predicts a `Refused` outcome shape, NOT a release).  Derived PURELY from the resolution,
/// the doc's ORIGIN, and the model's OWN tracked state (active offline session, origin-blocked hold),
/// NOT from any production call.  The load-bearing anti-BRICK invariant is baked into the release
/// branch: EVERY legal completion yields `apply_state == "APPLIED"`, `fence_held == false`, and a
/// `node_mode` that is NEVER `"STOP_MODE"`.
///
/// Contract (SPEC, `delivery_reservation.rs` completion):
///   - Origin cross-check (1351-1359) — REFUSED (⇒ `None`) BEFORE any mutation: `NotAccepted` on an
///     OFFLINE-origin doc, `NotAcceptedOffline` on an ONLINE-origin doc, `MacReseed` on an
///     OFFLINE-origin doc (a seed rewind on the wrong origin would fork a live chain).
///   - Release branch (1367-1512): `apply_state` = "APPLIED"; `fence_held` = false (the sole
///     pointer-clear branch); `node_mode` = "BLOCKED" iff origin-blocked (offline `-11`, INV-05) /
///     else "GOING_ONLINE" iff an active offline session must drain / else "ONLINE"; `doc_state` =
///     "SENT" for `Accepted` (issued) / "REQUIRES_MANUAL_RECONCILIATION" otherwise.
pub fn released_witness(
    resolution: OperatorResolutionKind,
    online_origin: bool,
    has_active_offline_session: bool,
    origin_blocked: bool,
) -> Option<ReleasedWitness> {
    // Origin cross-check (delivery_reservation.rs:1351-1359): a resolution whose origin contradicts
    // the doc's origin is fail-closed BEFORE any mutation — the model predicts Refused (None).
    let refused = match resolution {
        OperatorResolutionKind::NotAccepted => !online_origin, // ONLINE origin only
        OperatorResolutionKind::NotAcceptedOffline => online_origin, // OFFLINE origin only
        OperatorResolutionKind::MacReseed => !online_origin,   // ONLINE origin only
        OperatorResolutionKind::Accepted => false,             // valid on both origins
    };
    if refused {
        return None;
    }
    let node_mode = if origin_blocked {
        "BLOCKED"
    } else if has_active_offline_session {
        "GOING_ONLINE"
    } else {
        "ONLINE"
    };
    let doc_state = match resolution {
        OperatorResolutionKind::Accepted => "SENT",
        OperatorResolutionKind::NotAccepted
        | OperatorResolutionKind::NotAcceptedOffline
        | OperatorResolutionKind::MacReseed => "REQUIRES_MANUAL_RECONCILIATION",
    };
    Some(ReleasedWitness {
        apply_state: "APPLIED",
        node_mode,
        fence_held: false,
        doc_state,
    })
}

/// bd `PRRO_GATE-k3y` — the operator shift-state edge a completion applies to a SHIFT-FAMILY held
/// document, per design §3.4.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ShiftEdge {
    /// No shift edge: a non-shift-family document, an OFFLINE **Accepted** shift-family document
    /// (the drain finalize owns the forward edge, §4.1 edges 5/13), or an origin-mismatched
    /// resolution (the core's origin cross-check is the authority and fails it closed anyway).
    NoEdge,
    /// Apply `from -> to`, CAS-guarded on `from`. A mismatch is a projection failure and the WHOLE
    /// completion rolls back.
    Move(ShiftState, ShiftState),
    /// `MacReseed` on a shift-family document: §3.4 has no such cell — a `-12` chain-seed correction
    /// is not defined for SHIFT_OPEN / SHIFT_CLOSE / Z_REPORT. Fail-closed before any mutation.
    Refused,
}

/// bd `PRRO_GATE-k3y` — INDEPENDENT re-derivation of the §3.4 shift-projection matrix that
/// `operator_completion::complete_operator_resolution` applies.
///
/// Deliberately NOT importing production's `shift_projection`: this value is compared against
/// reality by the U1 D2 `shift_state` differential, so importing the production matrix would make
/// that assertion tautological and the oracle would lose the ability to catch a WRONG prod matrix.
/// It is written from the spec, exactly like [`released_witness`] and
/// [`macreseed_completion_releases`], whose directed teeth prove the real seam agrees.
///
/// Every cell is listed, including ones the current alphabet may not reach. That is the bd
/// `PRRO_GATE-01g` lesson: an "unreachable, generator-excluded" note is written about the alphabet
/// of its day and silently rots when a symbol is added.
pub fn operator_shift_edge(
    doc_type: DocType,
    online: bool,
    resolution: OperatorResolutionKind,
) -> ShiftEdge {
    use DocType::{ShiftClose, ShiftOpen, ZReport};
    use OperatorResolutionKind as R;
    use ShiftState::{
        Closed, Closing, ClosingLocalPendingDrain, Opened, OpenedLocalPendingDrain, Opening,
    };
    match (doc_type, online, resolution) {
        // ── online shift-family ──
        (ShiftOpen, true, R::Accepted) => ShiftEdge::Move(Opening, Opened),
        (ShiftOpen, true, R::NotAccepted) => ShiftEdge::Move(Opening, Closed),
        (ShiftClose | ZReport, true, R::Accepted) => ShiftEdge::Move(Closing, Closed),
        (ShiftClose | ZReport, true, R::NotAccepted) => ShiftEdge::Move(Closing, Opened),
        // ── offline shift-family NOT-accepted rollback ──
        (ShiftOpen, false, R::NotAcceptedOffline) => {
            ShiftEdge::Move(OpenedLocalPendingDrain, Closed)
        }
        (ShiftClose | ZReport, false, R::NotAcceptedOffline) => {
            ShiftEdge::Move(ClosingLocalPendingDrain, OpenedLocalPendingDrain)
        }
        // Offline shift-family Accepted: the drain finalize owns the forward edge, not the operator.
        (ShiftOpen | ShiftClose | ZReport, false, R::Accepted) => ShiftEdge::NoEdge,
        // MacReseed on any shift-family document has no §3.4 cell.
        (ShiftOpen | ShiftClose | ZReport, _, R::MacReseed) => ShiftEdge::Refused,
        // Non-shift-family, or an origin-mismatched resolution.
        _ => ShiftEdge::NoEdge,
    }
}

/// CS-3 MacReseed (task #18 (B)) — the INDEPENDENT model prediction of whether a `-12` MacReseed
/// completion RELEASES the hold, composing the THREE prod fail-closed gates in
/// `complete_operator_pending` (`delivery_reservation.rs`): the ORIGIN cross-check (MacReseed is
/// ONLINE-origin only, :1378 `MacReseedNotOfflineDefined`), guard A (the hold's `node_effect` must be
/// `MacReseedPending`, :1393 `MacReseedHoldMismatch`), and guard B (the operator seed must equal the
/// last-issued chain tip, :1408 `MacReseedSeedMismatch`).  Encoded from the SPEC, NOT read from prod —
/// the `macreseed_*` directed teeth prove the REAL seam agrees. All three must hold to release; any one
/// failing is a fail-closed refusal BEFORE any mutation (hold intact, seed unchanged).
pub fn macreseed_completion_releases(
    online_origin: bool,
    hold_is_macreseed_pending: bool,
    seed_matches_tip: bool,
) -> bool {
    online_origin && hold_is_macreseed_pending && seed_matches_tip
}
