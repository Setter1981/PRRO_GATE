//! CS-4 port + capability skeleton for spec #6 — **compiled proof of the normative shape**.
//!
//! Build & run (pinned toolchain 1.95.0, no Cargo project, no dependencies):
//! ```text
//! rustc --edition 2021 --test docs/superpowers/specs/2026-08-27-spec6-port-skeleton.rs -o /tmp/skel && /tmp/skel
//! ```
//!
//! ## What this artifact DOES prove
//! 1. the port traits are generic-AFIT and compile (no `dyn`, no boxing, no `async-trait`);
//! 2. the §6.1 capability flow type-checks END TO END: receipt → `AuthorizedSubmission`
//!    → consumed by `submit_authorized` → sealed `AttemptObservationFacts` → CONSUMED by
//!    `into_cas_tuple()` (binding fields included) → `Record`;
//! 3. coherence is enforced BEFORE the wire: a wrong-document / wrong-hash / wrong-binding
//!    receipt refuses with **zero wire calls** (asserted by a counting fake);
//! 4. the ONLY plan constructible from a post-marker refusal is the inbox terminalise;
//! 5. a wrong-FN lease yields a TYPED refusal (not a panic) with zero store writes;
//! 6. every `(phase, plan, outcome)` the fakes produce is checked against the §5.1.3 matrix —
//!    a test cannot pass on a pair the spec calls `InvariantBreach` (the round-9 defect);
//! 7. the production-shaped executor future is `Send`.
//!
//! ## What it does NOT prove (stated so the artifact is not over-read)
//! - that the real store/DPS adapters behave correctly — that is the twin-DB harness (§7.2);
//! - cross-crate unforgeability of the lease proof: **Rust cannot express it** (§2.5 says so
//!   plainly and relies on the adapter + R6-16 instead);
//! - the store's SQL, triggers, or crash boundaries (Appendix A + the harness own those).
#![forbid(unsafe_code)]

use std::future::Future;
use std::sync::atomic::{AtomicUsize, Ordering};

// ═══ stand-ins ═════════════════════════════════════════════════════════════════════
// OWNERSHIP NOTE (round-9 correction): `DocumentId`/`RequestId` DO live in prro-domain
// (`ids.rs`). `FiscalNumber` and `ReservationId` do NOT yet — today `ReservationId` is a
// `[u8;16]` alias inside the store adapter and the fiscal number travels as `&str`. CS-4a
// promotes both into prro-domain as newtypes (additive, facade re-export), which is where the
// conversion boundary lives; until then these stand-ins mark the intent.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct FiscalNumber(pub u64);
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct RequestId(pub [u8; 16]);
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct DocumentId(pub [u8; 16]);
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct ReservationId(pub [u8; 16]);
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct EnvelopeHash(pub [u8; 32]);

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct DpsProtocolBinding {
    pub protocol_id: u8,
    pub contract_version: u32,
    pub capability_profile_version: Option<u32>,
    pub endpoint_config_revision: Option<u32>,
}
#[derive(Clone, Debug)]
pub struct BoundSignedEnvelope {
    pub bytes: Vec<u8>,
    pub binding: DpsProtocolBinding,
    pub hash: EnvelopeHash,
}
#[derive(Clone, Copy, Debug)]
pub struct WireReply(pub i32);
#[derive(Clone, Copy, Debug)]
pub struct PortRefusal(pub &'static str);
#[derive(Clone, Debug)]
pub struct StoreError(pub String);

/// Typed engine-level refusals — never a panic on a server path (round-9 fix).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum EngineRefusal {
    LeaseMismatch { held: FiscalNumber, wanted: FiscalNumber },
    ReceiptIncoherent(&'static str),
    /// The store reported a breach — STOP/RMR, never a silently accepted success (#6).
    Breach { phase: Phase, plan: PlanKind },
    /// The triple is not in §5.1.3 — an unmapped pair is itself an invariant breach (#14).
    Unmapped { phase: Phase, plan: PlanKind },
    /// §5.4 pre-side-effect rule: reload the view and re-decide, at most once.
    RecomputeOnce,
    Store(String),
}

// ═══ §2.5 lease proof — borrows the REAL guard (self-adversarial finding #1) ══════
// The engine is generic over the guard TYPE, so it borrows whatever the adapter holds
// (`tokio::sync::OwnedMutexGuard<()>` in production) while naming no tokio type itself.
// Round-11's `AdapterGuard` was an engine-side stand-in with a public ctor: dropping the real
// guard and then minting a proof still compiled, so the "cannot outlive the guard" claim was
// FALSE. With the borrow below that sequence fails to compile (E0505).
pub struct AdapterLeaseToken<'g, G: ?Sized> {
    guard: &'g G,
    fn_id: FiscalNumber,
}
impl<'g, G: ?Sized> AdapterLeaseToken<'g, G> {
    /// Adapter-side. Cross-crate unforgeability is NOT expressible in Rust (stated, not
    /// claimed); the LIFETIME is, and is now enforced by this borrow.
    pub fn minted_by_adapter(guard: &'g G, fn_id: FiscalNumber) -> Self {
        Self { guard, fn_id }
    }
    pub fn guard(&self) -> &'g G {
        self.guard
    }
}
#[derive(Clone, Copy)]
pub struct FnLeaseProof<'a, 'g: 'a, G: ?Sized>(&'a AdapterLeaseToken<'g, G>);
impl<'a, 'g: 'a, G: ?Sized> FnLeaseProof<'a, 'g, G> {
    pub fn of(token: &'a AdapterLeaseToken<'g, G>) -> Self {
        Self(token)
    }
    pub fn fiscal_number(&self) -> FiscalNumber {
        self.0.fn_id
    }
}

// ═══ §5.1 plan / outcome (the subset under review) ═════════════════════════════════
#[derive(Debug)]
pub struct SendIntentFacts {
    pub request: RequestId,
    pub document: DocumentId,
    pub envelope_hash: EnvelopeHash,
    pub binding: DpsProtocolBinding,
}
#[derive(Debug)]
pub struct RefusalTerminalisePlan {
    pub request: RequestId,
    pub event: &'static str,
    pub code: &'static str,
    pub abort_dangling: bool,
}
#[derive(Debug)]
pub struct RecordPlanV1 {
    pub authority: AttemptObservationFacts,
    pub node_effect: u8,
}
#[derive(Debug)]
pub enum TransitionPlanV1 {
    SendIntent(SendIntentFacts),
    Record(RecordPlanV1),
    RefusalTerminalise(RefusalTerminalisePlan),
    SignDefectAbort { document: DocumentId },
    FinalizeAck { document: DocumentId },
}
/// All 24 plan kinds (§5.1). The matrix matches this enum EXHAUSTIVELY — adding a variant
/// fails to compile until it is mapped (round-10 blocker 4).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum PlanKind {
    AcquireSnapshotReloadReject,
    AcquireProceed,
    AcquireResume,
    AcquireReject,
    SignPinFresh,
    SignPinReentry,
    SignPersist,
    SignDefectAbort,
    InboxSyntheticBeginInsert,
    OfflineAckCommit,
    OfflineAckUnstampedAbort,
    OfflineAckRefused,
    SendIntent,
    SendIntentSignerRefusedAudit,
    Record,
    ApplyAcceptedOnlineIssuance,
    ApplyRejectedPreSent,
    ApplyErrorRetryable,
    ApplyHeldTransient,
    KvtAdvanceFromSent,
    FinalizeAck,
    PreAcquireTerminalise,
    RefusalTerminalise,
    EscalateShiftToManualRecon,
    Audit,
}

impl TransitionPlanV1 {
    pub fn kind(&self) -> PlanKind {
        match self {
            Self::SendIntent(_) => PlanKind::SendIntent,
            Self::Record(_) => PlanKind::Record,
            Self::RefusalTerminalise(_) => PlanKind::RefusalTerminalise,
            Self::SignDefectAbort { .. } => PlanKind::SignDefectAbort,
            Self::FinalizeAck { .. } => PlanKind::FinalizeAck,
        }
    }
}

#[derive(Debug)]
pub struct SendIntentReceipt {
    pub reservation_id: ReservationId,
    pub document_id: DocumentId,
    pub request_id: RequestId,
    pub attempt_no: i64,
    pub authorized_generation: i64,
    pub envelope_hash: EnvelopeHash,
    pub binding: DpsProtocolBinding,
}
#[derive(Debug)]
pub struct AppliedFacts {
    pub server_fiscal_no: Option<String>,
}
#[derive(Debug)]
pub struct HeldFacts {
    pub reservation_id: ReservationId,
}
#[derive(Debug)]
pub struct BreachFacts(pub &'static str);

/// What a lane returns: the outcome AND the continuation the matrix assigned it. Tests assert
/// the CONTINUATION, so deleting or changing a mapped cell now REDs (finding #14).
#[derive(Debug)]
pub struct CommandStep {
    pub outcome: ApplyOutcome,
    pub continuation: Continuation,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum EmptyCommitKind {
    AcquireNoop,
    AcquireSnapshotRejectLoserNoop,
    PreAcquireNotNew,
    SignPersistCasNotApplied,
    /// stage_sign.rs:833-852 — the deterministic-defect abort's own tx: when
    /// `transition_state(PREPARED→ABORTED)` is not `Applied` the envelope commits EMPTY and
    /// returns the outcome. Round-11: this live branch had no arm.
    SignAbortTransitionNoop,
    // Finding #11 — the six live `PinResult` refusals; each commits EMPTY and then the stage's
    // Err reaches inline.rs:861-866's mandatory terminalise (stage_sign.rs:278/:282/:305/:321/
    // :346/:389). Without these, every routine P2 refusal classified as InvariantBreach ⇒ STOP.
    SignPinRowMissing,
    SignPinStateConflict,
    SignPinD5GateBlocked,
    SignPinSnapshotIdMismatch,
    SignPinNodeStateMissing,
    SignPinLost,
    SendDocumentMissing,
    SendStateConflict,
    SendOfflineDocRoutedOnline,
    SendSignedArtifactMissing,
    SendEnvelopeBuildFailed,
    ApplyStaleGeneration,
    FinalizeAlreadyAcked,
    FinalizeStateConflict,
    FinalizeDocumentMissing,
}

#[derive(Debug)]
pub enum ApplyOutcome {
    Applied(AppliedFacts),
    SendIntentCommitted(SendIntentReceipt),
    EmptyCommit(EmptyCommitKind),
    Held(HeldFacts),
    Conflict(&'static str),
    InvariantBreach(BreachFacts),
}
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum OutcomeKind {
    Applied,
    SendIntentCommitted,
    EmptyCommit(EmptyCommitKind),
    Held,
    Conflict,
    InvariantBreach,
}
impl ApplyOutcome {
    pub fn kind(&self) -> OutcomeKind {
        match self {
            Self::Applied(_) => OutcomeKind::Applied,
            Self::SendIntentCommitted(_) => OutcomeKind::SendIntentCommitted,
            Self::EmptyCommit(k) => OutcomeKind::EmptyCommit(*k),
            Self::Held(_) => OutcomeKind::Held,
            Self::Conflict(_) => OutcomeKind::Conflict,
            Self::InvariantBreach(_) => OutcomeKind::InvariantBreach,
        }
    }
}

/// §5.1.3 — the matrix is keyed on (PHASE, plan, outcome): the same (plan, outcome) pair has
/// different continuations in different phases (round-9 fix: `FinalizeAck + StateConflict` is
/// structural drift at P10c but a swallowed re-read inside the Z-quiescence pass).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Phase {
    P1Acquire,
    P1Snapshot,
    FBegin,
    P2SignPin,
    P4SignPersist,
    P3Abort,
    P5OfflineAck,
    /// Round-10 split: BEFORE tx D commits nothing durable exists for this attempt, so a
    /// `Conflict` may recompute once. After `SendIntentCommitted` the command is
    /// post-CALL_STARTED and §5.4 forbids any retry, forever.
    P6PreCommit,
    P6Committed,
    P7RWireRefused,
    P8Record,
    P9Apply,
    P10bKvt,
    P10cFinalize,
    PZ1aQuiescenceFinalize,
    Refusal,
    Escalation,
    AnyAudit,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Continuation {
    Advance,
    TerminalSuccess,
    TerminalRefusal,
    /// Round-10 fix: several stage outcomes are NOT terminal — the live path performs a
    /// SECOND, mandatory commit (`RefusalTerminalise`) afterwards, which is its own crash
    /// boundary (Appendix A.3). Modelling them as `TerminalRefusal` erased that boundary.
    ThenRefusalTerminalise,
    RecomputeOnce,
    BenignDrop,
    StructuralDrift,
    SwallowedRetryRead,
    /// Round-11: a `WorkerProcessResult::Noop` is NOT a refusal and NOT progress — the live
    /// path (`inline.rs:825-850`) writes the best-effort `INLINE_NOOP_UNEXPECTED` audit and
    /// then RESOLVES AGAINST THE LEDGER; the public outcome can be success, in-progress,
    /// refusal or Internal depending on what the ledger holds.
    ResolveAgainstLedger,
    /// Round-11: a `Conflict` observed after the durable marker is NOT an `InvariantBreach`.
    /// Retry is forbidden, and ownership of the resolution passes to P8/P9, boot recovery or
    /// the operator. Mapping it to `None` (= breach) was wrong.
    PostMarkerResolutionOwned,
    Breach,
}

/// Round-11: how the executor must treat a `StoreError` from a plan — a store `Err` is NOT an
/// `ApplyOutcome`, so the matrix alone could not say what happens to the MANDATORY follow-up.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum StoreErrDisposition {
    /// Logged; the command CONTINUES to its mandatory next commit (best-effort sites).
    SwallowAndContinue,
    /// Finding #4: the live path does NOT abort here — it performs the mandatory
    /// `terminalise_inbox` (inline.rs:810/:864/:877/:913/:1124). Aborting would leave the inbox
    /// resting PROCESSING forever where today it is durably REJECTED + audited.
    ThenMandatoryTerminalise,
    /// Abort fail-loud — only where the live path has no compensating commit.
    FailLoud,
}
pub fn store_err_disposition(plan: PlanKind) -> StoreErrDisposition {
    use PlanKind as P;
    use StoreErrDisposition::*;
    match plan {
        // stage_sign.rs:537 — the whole Result is matched only for logging (:855-879), and the
        // original sign error proceeds to the mandatory RefusalTerminalise regardless.
        P::SignDefectAbort => SwallowAndContinue,
        // The two PROPAGATING audit sites (dispatch.rs:226 -> inline.rs:877,
        // backlog_drain.rs:2493 -> inline.rs:944) reach a mandatory terminalise.
        P::Audit => ThenMandatoryTerminalise,
        P::AcquireSnapshotReloadReject
        | P::AcquireProceed
        | P::AcquireResume
        | P::AcquireReject
        | P::SignPinFresh
        | P::SignPinReentry
        // Every stage whose Err the live inline path catches and terminalises.
        | P::SignPersist
        | P::InboxSyntheticBeginInsert
        | P::OfflineAckCommit
        | P::OfflineAckUnstampedAbort
        | P::OfflineAckRefused
        | P::SendIntent
        | P::SendIntentSignerRefusedAudit
        | P::Record
        | P::ApplyAcceptedOnlineIssuance
        | P::ApplyRejectedPreSent
        | P::ApplyErrorRetryable
        | P::ApplyHeldTransient
        | P::KvtAdvanceFromSent
        | P::FinalizeAck
        | P::EscalateShiftToManualRecon => ThenMandatoryTerminalise,
        // The terminalise itself has nothing after it — its failure is the fail-loud one
        // (inline.rs:477 "terminalise_inbox failed — inbox row NOT terminalised").
        P::PreAcquireTerminalise | P::RefusalTerminalise => FailLoud,
    }
}

/// §5.1.3, executable. `None` ⇒ the spec calls the triple an `InvariantBreach`.
///
/// EXHAUSTIVENESS (round-10 blocker 4): the outer match covers every `PlanKind` with **no
/// wildcard**, so adding a plan fails to compile here. `phase_guard` / `outcome_guard` below
/// are exhaustive over `Phase` / `OutcomeKind`, and the tests call them — so adding a phase or
/// an outcome fails to compile too.
pub fn matrix(phase: Phase, plan: PlanKind, outcome: OutcomeKind) -> Option<Continuation> {
    use Continuation as C;
    use EmptyCommitKind as E;
    use OutcomeKind as O;
    use Phase as F;
    use PlanKind as P;

    // Finding #6: NO short-circuit. Mapping `InvariantBreach` to `Some(Breach)` made
    // `is_some()`-style gates permanently open on the one outcome they name. A breach is
    // resolved by `resolve()` below, which REFUSES it.
    match plan {
        P::AcquireSnapshotReloadReject => match (phase, outcome) {
            (F::P1Snapshot, O::Applied) => Some(C::TerminalRefusal),
            // Round-11: the loser arm returns WorkerProcessResult::Noop, which the live path
            // resolves against the ledger — not `Advance`.
            (F::P1Snapshot, O::EmptyCommit(E::AcquireSnapshotRejectLoserNoop)) => {
                Some(C::ResolveAgainstLedger)
            }
            _ => None,
        },
        P::AcquireProceed => match (phase, outcome) {
            (F::P1Acquire, O::Applied) => Some(C::Advance),
            (F::P1Acquire, O::EmptyCommit(E::AcquireNoop)) => Some(C::ResolveAgainstLedger),
            (F::P1Acquire, O::Conflict) => Some(C::RecomputeOnce),
            _ => None,
        },
        P::AcquireResume => match (phase, outcome) {
            (F::P1Acquire, O::Applied) => Some(C::Advance),
            (F::P1Acquire, O::EmptyCommit(E::AcquireNoop)) => Some(C::ResolveAgainstLedger),
            _ => None,
        },
        P::AcquireReject => match (phase, outcome) {
            (F::P1Acquire, O::Applied) => Some(C::TerminalRefusal),
            _ => None,
        },
        P::SignPinFresh | P::SignPinReentry => match (phase, outcome) {
            (F::P2SignPin, O::Applied) => Some(C::Advance),
            (F::P2SignPin, O::Conflict) => Some(C::RecomputeOnce),
            // #11: routine refusals — mandatory terminalise, NOT a breach.
            (F::P2SignPin, O::EmptyCommit(E::SignPinRowMissing))
            | (F::P2SignPin, O::EmptyCommit(E::SignPinStateConflict))
            | (F::P2SignPin, O::EmptyCommit(E::SignPinD5GateBlocked))
            | (F::P2SignPin, O::EmptyCommit(E::SignPinSnapshotIdMismatch))
            | (F::P2SignPin, O::EmptyCommit(E::SignPinNodeStateMissing))
            | (F::P2SignPin, O::EmptyCommit(E::SignPinLost)) => Some(C::ThenRefusalTerminalise),
            _ => None,
        },
        // Round-10 fix: the CAS-not-applied branch commits an EMPTY tx and THEN the stage
        // returns Err (stage_sign.rs:593-596), which inline.rs:861-866 turns into a mandatory
        // RefusalTerminalise that ABORTS the dangling PREPARED doc. Not terminal here.
        P::SignPersist => match (phase, outcome) {
            (F::P4SignPersist, O::Applied) => Some(C::Advance),
            (F::P4SignPersist, O::EmptyCommit(E::SignPersistCasNotApplied)) => {
                Some(C::ThenRefusalTerminalise)
            }
            _ => None,
        },
        // Best-effort FIRST commit; the original sign error continues to the mandatory
        // terminalise regardless of Applied / EmptyCommit / Err.
        // Round-11: NO `EmptyCommit(_)` wildcard — it made foreign kinds legal here.
        P::SignDefectAbort => match (phase, outcome) {
            (F::P3Abort, O::Applied)
            | (F::P3Abort, O::EmptyCommit(E::SignAbortTransitionNoop)) => {
                Some(C::ThenRefusalTerminalise)
            }
            _ => None,
        },
        P::InboxSyntheticBeginInsert => match (phase, outcome) {
            (F::FBegin, O::Applied) => Some(C::Advance),
            (F::FBegin, O::Conflict) => Some(C::TerminalRefusal), // 503 BEGIN_PENDING
            _ => None,
        },
        P::OfflineAckCommit => match (phase, outcome) {
            (F::P5OfflineAck, O::Applied) => Some(C::TerminalSuccess),
            _ => None,
        },
        // Round-10 fix: inline.rs:898-904 performs a SEPARATE terminalise commit afterwards.
        P::OfflineAckUnstampedAbort | P::OfflineAckRefused => match (phase, outcome) {
            (F::P5OfflineAck, O::Applied) => Some(C::ThenRefusalTerminalise),
            _ => None,
        },
        P::SendIntent => match (phase, outcome) {
            (F::P6PreCommit, O::SendIntentCommitted) => Some(C::Advance),
            (F::P6PreCommit, O::EmptyCommit(E::SendStateConflict)) => {
                Some(C::ThenRefusalTerminalise)
            }
            (F::P6PreCommit, O::EmptyCommit(E::SendDocumentMissing))
            | (F::P6PreCommit, O::EmptyCommit(E::SendOfflineDocRoutedOnline))
            | (F::P6PreCommit, O::EmptyCommit(E::SendSignedArtifactMissing))
            | (F::P6PreCommit, O::EmptyCommit(E::SendEnvelopeBuildFailed)) => {
                Some(C::ThenRefusalTerminalise)
            }
            // Legal ONLY pre-commit: nothing durable exists for this attempt yet.
            (F::P6PreCommit, O::Conflict) => Some(C::RecomputeOnce),
            // After the marker: never a retry — but NOT a breach either (round-11):
            // ownership of the resolution passes to P8/P9, boot or the operator.
            (F::P6Committed, O::Conflict) => Some(C::PostMarkerResolutionOwned),
            _ => None,
        },
        P::SendIntentSignerRefusedAudit => match (phase, outcome) {
            (F::P6PreCommit, O::Applied) => Some(C::ThenRefusalTerminalise),
            _ => None,
        },
        P::Record => match (phase, outcome) {
            (F::P8Record, O::Applied) => Some(C::Advance),
            // #8: the full-authority CAS miss is `RecordError::AuthorityMismatch`, documented
            // as A HARD error (delivery_reservation.rs:625-629/:716-718); the envelope rolls
            // back into inline.rs:911-914's INLINE_SEND_ERROR terminalise. Not a benign drop.
            (F::P8Record, O::Conflict) => Some(C::ThenRefusalTerminalise),
            _ => None,
        },
        // #10: only the ACCEPTED apply advances; reject/ER are followed by the live escalate +
        // terminalise (inline.rs:924-953).
        P::ApplyAcceptedOnlineIssuance => match (phase, outcome) {
            (F::P9Apply, O::Applied) => Some(C::Advance),
            (F::P9Apply, O::EmptyCommit(E::ApplyStaleGeneration)) => Some(C::BenignDrop),
            (F::P9Apply, O::Conflict) => Some(C::BenignDrop),
            _ => None,
        },
        P::ApplyRejectedPreSent | P::ApplyErrorRetryable => match (phase, outcome) {
            (F::P9Apply, O::Applied) => Some(C::ThenRefusalTerminalise),
            (F::P9Apply, O::EmptyCommit(E::ApplyStaleGeneration)) => Some(C::BenignDrop),
            (F::P9Apply, O::Conflict) => Some(C::BenignDrop),
            _ => None,
        },
        // #12: the DOMINANT live apply family (-12/-6/SubmittedUnknown ⇒ HeldNotAutoRelease,
        // delivery_reservation.rs:1002) had no plan at all.
        P::ApplyHeldTransient => match (phase, outcome) {
            (F::P9Apply, O::Held) => Some(C::TerminalRefusal),
            _ => None,
        },
        P::KvtAdvanceFromSent => match (phase, outcome) {
            (F::P10bKvt, O::Applied) => Some(C::Advance),
            _ => None,
        },
        // The phase-key's proof: same plan+outcome, different continuation.
        P::FinalizeAck => match (phase, outcome) {
            (F::P10cFinalize, O::Applied) => Some(C::TerminalSuccess),
            (F::P10cFinalize, O::EmptyCommit(E::FinalizeAlreadyAcked)) => Some(C::TerminalSuccess),
            (F::P10cFinalize, O::EmptyCommit(E::FinalizeStateConflict))
            | (F::P10cFinalize, O::EmptyCommit(E::FinalizeDocumentMissing)) => {
                Some(C::StructuralDrift)
            }
            (F::PZ1aQuiescenceFinalize, O::Applied) => Some(C::Advance),
            // Round-11: enumerate the finalize kinds explicitly; a wildcard let
            // (PZ1a, FinalizeAck, EmptyCommit(AcquireNoop)) pass as legal.
            (F::PZ1aQuiescenceFinalize, O::EmptyCommit(E::FinalizeAlreadyAcked))
            | (F::PZ1aQuiescenceFinalize, O::EmptyCommit(E::FinalizeStateConflict))
            | (F::PZ1aQuiescenceFinalize, O::EmptyCommit(E::FinalizeDocumentMissing)) => {
                Some(C::SwallowedRetryRead)
            }
            _ => None,
        },
        P::PreAcquireTerminalise => match (phase, outcome) {
            (F::Refusal, O::Applied) => Some(C::TerminalRefusal),
            // #7: every live NotNew site does resolve_against_ledger, which can legally answer
            // 200 (inline.rs:688/710/819/1801/1818/1877/1894/1916/1936 -> :213-224).
            (F::Refusal, O::EmptyCommit(E::PreAcquireNotNew)) => Some(C::ResolveAgainstLedger),
            _ => None,
        },
        P::RefusalTerminalise => match (phase, outcome) {
            (F::Refusal, O::Applied) | (F::P7RWireRefused, O::Applied) => Some(C::TerminalRefusal),
            _ => None,
        },
        P::EscalateShiftToManualRecon => match (phase, outcome) {
            (F::Escalation, O::Applied) | (F::Escalation, O::Conflict) => {
                Some(C::ThenRefusalTerminalise)
            }
            _ => None,
        },
        // Round-10 fix: an audit does NOT universally "never gate progress" — dispatch.rs:226
        // and backlog_drain.rs:2493 PROPAGATE their error (Appendix A.4). A propagating audit
        // whose write fails surfaces as a store Err, which is not an ApplyOutcome at all; the
        // executor maps it to the mandatory terminalise. Only the swallowing sites advance.
        P::Audit => match (phase, outcome) {
            (F::AnyAudit, O::Applied) => Some(C::Advance),
            _ => None,
        },
    }
}

/// Exhaustive over `Phase` — adding a phase fails to compile (called from a test).
pub fn phase_guard(p: Phase) -> &'static str {
    match p {
        Phase::P1Acquire => "P1Acquire",
        Phase::P1Snapshot => "P1Snapshot",
        Phase::FBegin => "FBegin",
        Phase::P2SignPin => "P2SignPin",
        Phase::P4SignPersist => "P4SignPersist",
        Phase::P3Abort => "P3Abort",
        Phase::P5OfflineAck => "P5OfflineAck",
        Phase::P6PreCommit => "P6PreCommit",
        Phase::P6Committed => "P6Committed",
        Phase::P7RWireRefused => "P7RWireRefused",
        Phase::P8Record => "P8Record",
        Phase::P9Apply => "P9Apply",
        Phase::P10bKvt => "P10bKvt",
        Phase::P10cFinalize => "P10cFinalize",
        Phase::PZ1aQuiescenceFinalize => "PZ1aQuiescenceFinalize",
        Phase::Refusal => "Refusal",
        Phase::Escalation => "Escalation",
        Phase::AnyAudit => "AnyAudit",
    }
}
/// Exhaustive over `OutcomeKind` — adding an outcome fails to compile (called from a test).
pub fn outcome_guard(o: OutcomeKind) -> &'static str {
    match o {
        OutcomeKind::Applied => "Applied",
        OutcomeKind::SendIntentCommitted => "SendIntentCommitted",
        OutcomeKind::EmptyCommit(_) => "EmptyCommit",
        OutcomeKind::Held => "Held",
        OutcomeKind::Conflict => "Conflict",
        OutcomeKind::InvariantBreach => "InvariantBreach",
    }
}
/// Exhaustive over `EmptyCommitKind` — adding a kind fails to compile (called from a test).
pub fn empty_kind_guard(k: EmptyCommitKind) -> &'static str {
    match k {
        EmptyCommitKind::AcquireNoop => "AcquireNoop",
        EmptyCommitKind::AcquireSnapshotRejectLoserNoop => "AcquireSnapshotRejectLoserNoop",
        EmptyCommitKind::PreAcquireNotNew => "PreAcquireNotNew",
        EmptyCommitKind::SignPersistCasNotApplied => "SignPersistCasNotApplied",
        EmptyCommitKind::SignAbortTransitionNoop => "SignAbortTransitionNoop",
        EmptyCommitKind::SignPinRowMissing => "SignPinRowMissing",
        EmptyCommitKind::SignPinStateConflict => "SignPinStateConflict",
        EmptyCommitKind::SignPinD5GateBlocked => "SignPinD5GateBlocked",
        EmptyCommitKind::SignPinSnapshotIdMismatch => "SignPinSnapshotIdMismatch",
        EmptyCommitKind::SignPinNodeStateMissing => "SignPinNodeStateMissing",
        EmptyCommitKind::SignPinLost => "SignPinLost",
        EmptyCommitKind::SendDocumentMissing => "SendDocumentMissing",
        EmptyCommitKind::SendStateConflict => "SendStateConflict",
        EmptyCommitKind::SendOfflineDocRoutedOnline => "SendOfflineDocRoutedOnline",
        EmptyCommitKind::SendSignedArtifactMissing => "SendSignedArtifactMissing",
        EmptyCommitKind::SendEnvelopeBuildFailed => "SendEnvelopeBuildFailed",
        EmptyCommitKind::ApplyStaleGeneration => "ApplyStaleGeneration",
        EmptyCommitKind::FinalizeAlreadyAcked => "FinalizeAlreadyAcked",
        EmptyCommitKind::FinalizeStateConflict => "FinalizeStateConflict",
        EmptyCommitKind::FinalizeDocumentMissing => "FinalizeDocumentMissing",
    }
}

/// Exhaustive over `PlanKind` — the third compile guard.
pub fn plan_guard(p: PlanKind) -> &'static str {
    match p {
        PlanKind::AcquireSnapshotReloadReject => "AcquireSnapshotReloadReject",
        PlanKind::AcquireProceed => "AcquireProceed",
        PlanKind::AcquireResume => "AcquireResume",
        PlanKind::AcquireReject => "AcquireReject",
        PlanKind::SignPinFresh => "SignPinFresh",
        PlanKind::SignPinReentry => "SignPinReentry",
        PlanKind::SignPersist => "SignPersist",
        PlanKind::SignDefectAbort => "SignDefectAbort",
        PlanKind::InboxSyntheticBeginInsert => "InboxSyntheticBeginInsert",
        PlanKind::OfflineAckCommit => "OfflineAckCommit",
        PlanKind::OfflineAckUnstampedAbort => "OfflineAckUnstampedAbort",
        PlanKind::OfflineAckRefused => "OfflineAckRefused",
        PlanKind::SendIntent => "SendIntent",
        PlanKind::SendIntentSignerRefusedAudit => "SendIntentSignerRefusedAudit",
        PlanKind::Record => "Record",
        PlanKind::ApplyAcceptedOnlineIssuance => "ApplyAcceptedOnlineIssuance",
        PlanKind::ApplyRejectedPreSent => "ApplyRejectedPreSent",
        PlanKind::ApplyErrorRetryable => "ApplyErrorRetryable",
        PlanKind::ApplyHeldTransient => "ApplyHeldTransient",
        PlanKind::KvtAdvanceFromSent => "KvtAdvanceFromSent",
        PlanKind::FinalizeAck => "FinalizeAck",
        PlanKind::PreAcquireTerminalise => "PreAcquireTerminalise",
        PlanKind::RefusalTerminalise => "RefusalTerminalise",
        PlanKind::EscalateShiftToManualRecon => "EscalateShiftToManualRecon",
        PlanKind::Audit => "Audit",
    }
}

// ═══ §6.1 sealed authority ═════════════════════════════════════════════════════════
#[derive(Debug)]
pub struct AttemptObservationFacts {
    reservation_id: ReservationId,
    document_id: DocumentId,
    attempt_no: i64,
    authorized_generation: i64,
    envelope_hash: EnvelopeHash,
    binding: DpsProtocolBinding,
    reply: WireReply,
}
/// Round-9 fix: the live `record_outcome` CAS uses the protocol binding, so the tuple carries it.
#[derive(Debug)]
pub struct RecordCasTuple {
    pub reservation_id: ReservationId,
    pub document_id: DocumentId,
    pub attempt_no: i64,
    pub authorized_generation: i64,
    pub envelope_hash: EnvelopeHash,
    pub binding: DpsProtocolBinding,
    pub reply: WireReply,
}
impl AttemptObservationFacts {
    /// CONSUMING accessor — the same authority cannot back two Records.
    pub fn into_cas_tuple(self) -> RecordCasTuple {
        RecordCasTuple {
            reservation_id: self.reservation_id,
            document_id: self.document_id,
            attempt_no: self.attempt_no,
            authorized_generation: self.authorized_generation,
            envelope_hash: self.envelope_hash,
            binding: self.binding,
            reply: self.reply,
        }
    }
}

#[derive(Debug)]
pub struct UnobservedStartedFacts {
    request: RequestId,
    reservation_id: ReservationId,
    cause: &'static str,
}
/// Both post-marker refusals carry the SAME sealed facts and the SAME single consumption:
/// the wire refused, or the receipt was incoherent so the wire was never attempted. In both
/// cases the marker is durable, so the command owes the inbox terminalise (round-11 blocker 1:
/// the incoherence path used to return early and silently skip it).
#[derive(Debug)]
pub enum SubmitRefusedEvent {
    AfterMarkerNoCall(UnobservedStartedFacts),
    AfterMarkerIncoherentReceipt(UnobservedStartedFacts),
}
impl SubmitRefusedEvent {
    /// The ONE plan constructor. No reservation/node authority is expressible from this value.
    pub fn into_inbox_terminalise(self) -> TransitionPlanV1 {
        let (Self::AfterMarkerNoCall(f) | Self::AfterMarkerIncoherentReceipt(f)) = self;
        TransitionPlanV1::RefusalTerminalise(RefusalTerminalisePlan {
            request: f.request,
            event: "INLINE_SEND_ERROR",
            code: "SEND_INTERNAL",
            abort_dangling: false, // `inline.rs:410` excludes SENDING — the doc is NOT aborted
        })
    }
    pub fn reservation_id(&self) -> ReservationId {
        let (Self::AfterMarkerNoCall(f) | Self::AfterMarkerIncoherentReceipt(f)) = self;
        f.reservation_id
    }
    pub fn cause(&self) -> &'static str {
        let (Self::AfterMarkerNoCall(f) | Self::AfterMarkerIncoherentReceipt(f)) = self;
        f.cause
    }
}

/// The capability: receipt + the envelope it was authorized for. Non-Clone; private fields;
/// constructed ONLY by `authorize_submission` below.
pub struct AuthorizedSubmission {
    receipt: SendIntentReceipt,
    envelope: BoundSignedEnvelope,
}

// ═══ §2 ports — generic AFIT, `Send` bounds on every future ════════════════════════
pub trait StorePort: Sync {
    fn load_view(
        &self,
        fn_id: FiscalNumber,
    ) -> impl Future<Output = Result<LegacyFnStateView, StoreError>> + Send;
    fn apply(
        &self,
        phase: Phase,
        plan: TransitionPlanV1,
    ) -> impl Future<Output = Result<ApplyOutcome, StoreError>> + Send;
}
pub trait RawDpsPort: Sync {
    fn submit(
        &self,
        envelope: &BoundSignedEnvelope,
    ) -> impl Future<Output = Result<WireReply, PortRefusal>> + Send;
    fn probe(&self, q: &ProbeQuery) -> impl Future<Output = Result<ProbeReply, PortRefusal>> + Send;
}
#[derive(Debug, Default)]
pub struct LegacyFnStateView {
    pub mode: u8,
    pub fence_active: bool,
}
#[derive(Debug)]
pub struct ProbeQuery(pub DocumentId);
#[derive(Debug)]
pub struct ProbeReply(pub i32);

// ═══ §6.1 the delivery module — GENERIC (round-9 blocker 1: no `&dyn`) ═════════════
mod delivery {
    use super::*;

    /// What tx D + the coherence gate can produce. The distinction is load-bearing: only the
    /// last variant has a DURABLE marker, and only it owes the inbox terminalise.
    pub(super) enum AuthorizeOutcome {
        Authorized(AuthorizedSubmission),
        /// tx D refused BEFORE writing the marker (empty commit) — the matrix maps the kind.
        PreMarkerRefused(EmptyCommitKind, RequestId),
        /// tx D conflicted BEFORE writing the marker — recompute once (§5.4).
        PreMarkerConflict,
        /// The marker IS durable but the receipt does not describe what we asked to authorize.
        /// No wire happens, and the command still owes the terminalise.
        PostMarkerIncoherent(SubmitRefusedEvent),
    }

    /// tx D through the ONE write door, then the coherence gate, then the capability.
    pub(super) async fn authorize_submission<S: StorePort>(
        store: &S,
        facts: SendIntentFacts,
        envelope: BoundSignedEnvelope,
    ) -> Result<AuthorizeOutcome, StoreError> {
        let request = facts.request;   // Copy scalar, taken BEFORE the move (#15)
        let expect_doc = facts.document;
        let expect_hash = facts.envelope_hash;
        let expect_binding = facts.binding;
        let outcome = store
            .apply(Phase::P6PreCommit, TransitionPlanV1::SendIntent(facts))
            .await?;
        let receipt = match outcome {
            ApplyOutcome::SendIntentCommitted(r) => r,
            ApplyOutcome::EmptyCommit(k) => {
                return Ok(AuthorizeOutcome::PreMarkerRefused(k, request))
            }
            ApplyOutcome::Conflict(_) => return Ok(AuthorizeOutcome::PreMarkerConflict),
            other => {
                return Err(StoreError(format!(
                    "send-intent produced {:?}, which §5.1.3 does not map",
                    other.kind()
                )))
            }
        };
        // COHERENCE GATE — the marker is ALREADY durable here, so a mismatch is a post-marker
        // refusal (round-11 fix), not an early return.
        let incoherent = if receipt.document_id != expect_doc {
            Some("receipt document_id mismatch")
        } else if receipt.envelope_hash != expect_hash || envelope.hash != expect_hash {
            Some("envelope hash mismatch")
        } else if receipt.binding != expect_binding || envelope.binding != expect_binding {
            Some("protocol binding mismatch")
        } else {
            None
        };
        if let Some(cause) = incoherent {
            return Ok(AuthorizeOutcome::PostMarkerIncoherent(
                SubmitRefusedEvent::AfterMarkerIncoherentReceipt(UnobservedStartedFacts {
                    request: receipt.request_id,
                    reservation_id: receipt.reservation_id,
                    cause,
                }),
            ));
        }
        Ok(AuthorizeOutcome::Authorized(AuthorizedSubmission { receipt, envelope }))
    }

    /// Consumes the capability; the single caller of `RawDpsPort::submit`.
    pub(super) async fn submit_authorized<D: RawDpsPort>(
        dps: &D,
        auth: AuthorizedSubmission,
    ) -> Result<AttemptObservationFacts, SubmitRefusedEvent> {
        let AuthorizedSubmission { receipt, envelope } = auth;
        match dps.submit(&envelope).await {
            Ok(reply) => Ok(AttemptObservationFacts {
                reservation_id: receipt.reservation_id,
                document_id: receipt.document_id,
                attempt_no: receipt.attempt_no,
                authorized_generation: receipt.authorized_generation,
                envelope_hash: receipt.envelope_hash,
                binding: receipt.binding,
                reply,
            }),
            Err(PortRefusal(cause)) => {
                Err(SubmitRefusedEvent::AfterMarkerNoCall(UnobservedStartedFacts {
                    request: receipt.request_id,
                    reservation_id: receipt.reservation_id,
                    cause,
                }))
            }
        }
    }
}

// ═══ the executor ══════════════════════════════════════════════════════════════════
pub struct CompatibilityExecutor<S: StorePort, D: RawDpsPort> {
    pub store: S,
    pub dps: D,
}

impl<S: StorePort, D: RawDpsPort> CompatibilityExecutor<S, D> {
    pub async fn run_send_lane<G: ?Sized>(
        &self,
        lease: FnLeaseProof<'_, '_, G>,
        fn_id: FiscalNumber,
        facts: SendIntentFacts,
        envelope: BoundSignedEnvelope,
    ) -> Result<CommandStep, EngineRefusal> {
        // Typed refusal, not a panic: zero store writes on a wrong-FN lease.
        if lease.fiscal_number() != fn_id {
            return Err(EngineRefusal::LeaseMismatch { held: lease.fiscal_number(), wanted: fn_id });
        }
        let _view = self
            .store
            .load_view(fn_id)
            .await
            .map_err(|e| EngineRefusal::Store(e.0))?;
        let authorized = match delivery::authorize_submission(&self.store, facts, envelope)
            .await
            .map_err(|e| EngineRefusal::Store(e.0))?
        {
            delivery::AuthorizeOutcome::Authorized(a) => a,
            // Pre-marker: nothing durable for this attempt; the matrix maps the kind.
            delivery::AuthorizeOutcome::PreMarkerRefused(kind, request) => {
                let cont = resolve(
                    Phase::P6PreCommit,
                    PlanKind::SendIntent,
                    OutcomeKind::EmptyCommit(kind),
                )?;
                debug_assert_eq!(cont, Continuation::ThenRefusalTerminalise);
                // Finding #15: the request id is copied out BEFORE `facts` is moved.
                return self.terminalise(RefusalTerminalisePlan {
                    request,
                    event: "INLINE_SEND_REJECT",
                    code: "SEND_REFUSED",
                    abort_dangling: true,
                })
                .await;
            }
            delivery::AuthorizeOutcome::PreMarkerConflict => {
                return Err(EngineRefusal::RecomputeOnce);
            }
            // ROUND-11 BLOCKER 1: the marker is durable ⇒ the command OWES the terminalise.
            delivery::AuthorizeOutcome::PostMarkerIncoherent(ev) => {
                return self.consume_post_marker_refusal(ev).await;
            }
        };
        match delivery::submit_authorized(&self.dps, authorized).await {
            Ok(observed) => {
                let plan = TransitionPlanV1::Record(RecordPlanV1 {
                    authority: observed,
                    node_effect: 0,
                });
                let out = self
                    .store
                    .apply(Phase::P8Record, plan)
                    .await
                    .map_err(|e| EngineRefusal::Store(e.0))?;
                let continuation = resolve(Phase::P8Record, PlanKind::Record, out.kind())?;
                Ok(CommandStep { outcome: out, continuation })
            }
            Err(ev) => self.consume_post_marker_refusal(ev).await,
        }
    }

    /// The ONE consumption of a sealed post-marker refusal — shared by the wire-refused and
    /// the incoherent-receipt paths (round-11: they used to diverge, and only one terminalised).
    async fn consume_post_marker_refusal(
        &self,
        ev: SubmitRefusedEvent,
    ) -> Result<CommandStep, EngineRefusal> {
        let plan = ev.into_inbox_terminalise();
        let out = self
            .store
            .apply(Phase::P7RWireRefused, plan)
            .await
            .map_err(|e| EngineRefusal::Store(e.0))?;
        let continuation =
            resolve(Phase::P7RWireRefused, PlanKind::RefusalTerminalise, out.kind())?;
        Ok(CommandStep { outcome: out, continuation })
    }

    async fn terminalise(
        &self,
        plan: RefusalTerminalisePlan,
    ) -> Result<CommandStep, EngineRefusal> {
        let out = self
            .store
            .apply(Phase::Refusal, TransitionPlanV1::RefusalTerminalise(plan))
            .await
            .map_err(|e| EngineRefusal::Store(e.0))?;
        let continuation = resolve(Phase::Refusal, PlanKind::RefusalTerminalise, out.kind())?;
        Ok(CommandStep { outcome: out, continuation })
    }

    /// ROUND-11 BLOCKER 4: the q5u lane. The doc-abort commit is BEST-EFFORT — its `Err` is
    /// swallowed (`store_err_disposition`) — and the mandatory terminalise runs REGARDLESS.
    pub async fn run_sign_defect_abort_lane<G: ?Sized>(
        &self,
        lease: FnLeaseProof<'_, '_, G>,
        fn_id: FiscalNumber,
        request: RequestId,
        document: DocumentId,
    ) -> Result<CommandStep, EngineRefusal> {
        if lease.fiscal_number() != fn_id {
            return Err(EngineRefusal::LeaseMismatch { held: lease.fiscal_number(), wanted: fn_id });
        }
        let abort = self
            .store
            .apply(Phase::P3Abort, TransitionPlanV1::SignDefectAbort { document })
            .await;
        match (abort, store_err_disposition(PlanKind::SignDefectAbort)) {
            (Ok(out), _) => {
                let cont = resolve(Phase::P3Abort, PlanKind::SignDefectAbort, out.kind())?;
                debug_assert_eq!(cont, Continuation::ThenRefusalTerminalise);
            }
            (Err(_e), StoreErrDisposition::SwallowAndContinue)
            | (Err(_e), StoreErrDisposition::ThenMandatoryTerminalise) => { /* logged; continue */ }
            (Err(e), StoreErrDisposition::FailLoud) => return Err(EngineRefusal::Store(e.0)),
        }
        self.terminalise(RefusalTerminalisePlan {
            request,
            event: "INLINE_SIGN_FAIL",
            code: "SIGN_DEFECT",
            abort_dangling: true,
        })
        .await
    }
}

/// The executor's legality gate. Findings #6/#14: it must (a) reject `InvariantBreach`
/// outright and (b) RETURN the continuation, so the executor branches on the VALUE and every
/// mapped cell becomes observable — previously 23 of 41 arms could be deleted with all tests
/// green because nothing ever read them.
fn resolve(
    phase: Phase,
    plan: PlanKind,
    outcome: OutcomeKind,
) -> Result<Continuation, EngineRefusal> {
    if matches!(outcome, OutcomeKind::InvariantBreach) {
        return Err(EngineRefusal::Breach { phase, plan });
    }
    matrix(phase, plan, outcome).ok_or(EngineRefusal::Unmapped { phase, plan })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Stands in for the adapter-owned `tokio::sync::OwnedMutexGuard<()>`.
    struct FakeOwnedGuard;

    const HASH: EnvelopeHash = EnvelopeHash([9; 32]);
    const BINDING: DpsProtocolBinding = DpsProtocolBinding {
        protocol_id: 1,
        contract_version: 1,
        capability_profile_version: None,
        endpoint_config_revision: Some(3),
    };
    const DOC: DocumentId = DocumentId([3; 16]);
    const REQ: RequestId = RequestId([2; 16]);

    fn facts() -> SendIntentFacts {
        SendIntentFacts { request: REQ, document: DOC, envelope_hash: HASH, binding: BINDING }
    }
    fn envelope() -> BoundSignedEnvelope {
        BoundSignedEnvelope { bytes: vec![], binding: BINDING, hash: HASH }
    }

    #[derive(Default)]
    struct FakeStore {
        /// `true` ⇒ the receipt names a DIFFERENT document (the incoherence probe).
        wrong_document: bool,
        /// `true` ⇒ the best-effort abort tx fails (round-11 blocker 4).
        abort_errs: bool,
        writes: AtomicUsize,
        cas_tuples: AtomicUsize,
        terminalises: AtomicUsize,
    }
    impl StorePort for FakeStore {
        async fn load_view(&self, _fn_id: FiscalNumber) -> Result<LegacyFnStateView, StoreError> {
            Ok(LegacyFnStateView::default())
        }
        async fn apply(
            &self,
            phase: Phase,
            plan: TransitionPlanV1,
        ) -> Result<ApplyOutcome, StoreError> {
            self.writes.fetch_add(1, Ordering::SeqCst);
            let out = match plan {
                TransitionPlanV1::SendIntent(f) => {
                    ApplyOutcome::SendIntentCommitted(SendIntentReceipt {
                        reservation_id: ReservationId([1; 16]),
                        document_id: if self.wrong_document { DocumentId([0xEE; 16]) } else { f.document },
                        request_id: f.request,
                        attempt_no: 1,
                        authorized_generation: 7,
                        envelope_hash: f.envelope_hash,
                        binding: f.binding,
                    })
                }
                TransitionPlanV1::Record(p) => {
                    // The adapter's obligation: CONSUME the sealed authority for the CAS.
                    let tuple = p.authority.into_cas_tuple();
                    assert_eq!(tuple.binding, BINDING, "binding must reach the CAS");
                    assert_eq!(tuple.document_id, DOC);
                    self.cas_tuples.fetch_add(1, Ordering::SeqCst);
                    ApplyOutcome::Applied(AppliedFacts { server_fiscal_no: Some("510".into()) })
                }
                // §5.1.3: RefusalTerminalise at P7-R admits ONLY `Applied`.
                TransitionPlanV1::RefusalTerminalise(_) => {
                    self.terminalises.fetch_add(1, Ordering::SeqCst);
                    ApplyOutcome::Applied(AppliedFacts { server_fiscal_no: None })
                }
                TransitionPlanV1::SignDefectAbort { .. } => {
                    if self.abort_errs {
                        return Err(StoreError("abort tx failed".into()));
                    }
                    ApplyOutcome::EmptyCommit(EmptyCommitKind::SignAbortTransitionNoop)
                }
                TransitionPlanV1::FinalizeAck { .. } => {
                    ApplyOutcome::Applied(AppliedFacts { server_fiscal_no: None })
                }
            };
            // A fake may not invent a spec-illegal pair either.
            resolve(phase, out_plan_kind(phase), out.kind())
                .expect("a fake may not invent a spec-illegal triple");
            Ok(out)
        }
    }
    fn out_plan_kind(phase: Phase) -> PlanKind {
        match phase {
            Phase::P6PreCommit => PlanKind::SendIntent,
            Phase::P8Record => PlanKind::Record,
            Phase::P7RWireRefused | Phase::Refusal => PlanKind::RefusalTerminalise,
            Phase::P3Abort => PlanKind::SignDefectAbort,
            other => panic!("fake store not wired for {}", phase_guard(other)),
        }
    }

    struct FakeDps {
        ok: bool,
        calls: AtomicUsize,
    }
    impl RawDpsPort for FakeDps {
        async fn submit(&self, _e: &BoundSignedEnvelope) -> Result<WireReply, PortRefusal> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            if self.ok { Ok(WireReply(0)) } else { Err(PortRefusal("stale-binding")) }
        }
        async fn probe(&self, _q: &ProbeQuery) -> Result<ProbeReply, PortRefusal> {
            Ok(ProbeReply(0))
        }
    }

    fn block_on<F: Future>(f: F) -> F::Output {
        use std::task::{Context, Poll};
        let mut f = std::pin::pin!(f);
        let waker = std::task::Waker::noop();
        let mut cx = Context::from_waker(waker);
        loop {
            if let Poll::Ready(v) = f.as_mut().poll(&mut cx) {
                return v;
            }
        }
    }

    #[test]
    fn happy_path_consumes_the_capability_and_the_cas_tuple() {
        let ex = CompatibilityExecutor {
            store: FakeStore::default(),
            dps: FakeDps { ok: true, calls: AtomicUsize::new(0) },
        };
        let guard = FakeOwnedGuard;   // stands in for tokio::sync::OwnedMutexGuard<()>
        let token = AdapterLeaseToken::minted_by_adapter(&guard, FiscalNumber(42));
        let out = block_on(ex.run_send_lane(
            FnLeaseProof::of(&token),
            FiscalNumber(42),
            facts(),
            envelope(),
        ))
        .unwrap();
        assert!(matches!(out.outcome, ApplyOutcome::Applied(_)));
        assert_eq!(out.continuation, Continuation::Advance, "P8 Applied ⇒ Advance");
        assert_eq!(ex.dps.calls.load(Ordering::SeqCst), 1, "exactly one wire call");
        assert_eq!(ex.store.cas_tuples.load(Ordering::SeqCst), 1, "the sealed authority was consumed once");
    }

    #[test]
    fn p7r_refusal_terminalises_inbox_and_the_outcome_is_matrix_legal() {
        let ex = CompatibilityExecutor {
            store: FakeStore::default(),
            dps: FakeDps { ok: false, calls: AtomicUsize::new(0) },
        };
        let guard = FakeOwnedGuard;   // stands in for tokio::sync::OwnedMutexGuard<()>
        let token = AdapterLeaseToken::minted_by_adapter(&guard, FiscalNumber(42));
        let out = block_on(ex.run_send_lane(
            FnLeaseProof::of(&token),
            FiscalNumber(42),
            facts(),
            envelope(),
        ))
        .unwrap();
        // Round-9: assert the SPEC-LEGAL outcome. Finding #13: ALSO assert the mandatory
        // second commit and the continuation VALUE — the previous version stayed green when
        // `consume_post_marker_refusal` was replaced by a bare `Ok(Applied)`.
        assert!(matches!(out.outcome, ApplyOutcome::Applied(_)));
        assert_eq!(out.continuation, Continuation::TerminalRefusal);
        assert_eq!(ex.store.writes.load(Ordering::SeqCst), 2, "tx D + the mandatory terminalise");
        assert_eq!(ex.store.terminalises.load(Ordering::SeqCst), 1, "exactly one terminalise");
        assert_eq!(ex.store.cas_tuples.load(Ordering::SeqCst), 0, "no Record may happen after a refused wire");
    }

    #[test]
    fn incoherent_receipt_refuses_before_any_wire_call() {
        let ex = CompatibilityExecutor {
            store: FakeStore { wrong_document: true, ..Default::default() },
            dps: FakeDps { ok: true, calls: AtomicUsize::new(0) },
        };
        let guard = FakeOwnedGuard;   // stands in for tokio::sync::OwnedMutexGuard<()>
        let token = AdapterLeaseToken::minted_by_adapter(&guard, FiscalNumber(42));
        let out = block_on(ex.run_send_lane(
            FnLeaseProof::of(&token),
            FiscalNumber(42),
            facts(),
            envelope(),
        ))
        .expect("an incoherent receipt is a post-marker REFUSAL, not an early error");
        assert_eq!(ex.dps.calls.load(Ordering::SeqCst), 0, "ZERO wire calls on an incoherent receipt");
        // ROUND-11 BLOCKER 1: the marker is durable, so the inbox terminalise is OWED.
        assert_eq!(ex.store.writes.load(Ordering::SeqCst), 2, "tx D + the terminalise");
        assert_eq!(ex.store.terminalises.load(Ordering::SeqCst), 1, "exactly one terminalise");
        assert!(matches!(out.outcome, ApplyOutcome::Applied(_)));
        assert_eq!(out.continuation, Continuation::TerminalRefusal);
    }

    #[test]
    fn wrong_fn_lease_is_a_typed_refusal_with_zero_writes() {
        let ex = CompatibilityExecutor {
            store: FakeStore::default(),
            dps: FakeDps { ok: true, calls: AtomicUsize::new(0) },
        };
        let guard = FakeOwnedGuard;
        let token = AdapterLeaseToken::minted_by_adapter(&guard, FiscalNumber(7)); // FN-B…
        let err = block_on(ex.run_send_lane(
            FnLeaseProof::of(&token),
            FiscalNumber(42), // …for FN-A
            facts(),
            envelope(),
        ))
        .unwrap_err();
        assert_eq!(
            err,
            EngineRefusal::LeaseMismatch { held: FiscalNumber(7), wanted: FiscalNumber(42) }
        );
        assert_eq!(ex.store.writes.load(Ordering::SeqCst), 0, "zero store writes");
        assert_eq!(ex.dps.calls.load(Ordering::SeqCst), 0, "zero wire calls");
    }

    #[test]
    fn matrix_rejects_a_spec_illegal_pair() {
        // The round-9 defect in artifact form: RefusalTerminalise + EmptyCommit(AcquireNoop)
        // used to pass a `matches!(EmptyCommit(_))` assertion. The matrix calls it a breach.
        assert!(matrix(
            Phase::P7RWireRefused,
            PlanKind::RefusalTerminalise,
            OutcomeKind::EmptyCommit(EmptyCommitKind::AcquireNoop)
        )
        .is_none());
        // …and the same (plan, outcome) has DIFFERENT continuations in different phases.
        assert_eq!(
            matrix(
                Phase::P10cFinalize,
                PlanKind::FinalizeAck,
                OutcomeKind::EmptyCommit(EmptyCommitKind::FinalizeStateConflict)
            ),
            Some(Continuation::StructuralDrift)
        );
        assert_eq!(
            matrix(
                Phase::PZ1aQuiescenceFinalize,
                PlanKind::FinalizeAck,
                OutcomeKind::EmptyCommit(EmptyCommitKind::FinalizeStateConflict)
            ),
            Some(Continuation::SwallowedRetryRead)
        );
    }

    /// Round-10: the three compile guards are exercised over EVERY variant, so adding a
    /// `Phase`, an `OutcomeKind` or a `PlanKind` fails to compile until it is mapped.
    #[test]
    fn compile_guards_cover_every_variant() {
        use Phase::*;
        for p in [
            P1Acquire, P1Snapshot, FBegin, P2SignPin, P4SignPersist, P3Abort, P5OfflineAck,
            P6PreCommit, P6Committed, P7RWireRefused, P8Record, P9Apply, P10bKvt, P10cFinalize,
            PZ1aQuiescenceFinalize, Refusal, Escalation, AnyAudit,
        ] {
            assert!(!phase_guard(p).is_empty());
        }
        for o in [
            OutcomeKind::Applied,
            OutcomeKind::SendIntentCommitted,
            OutcomeKind::EmptyCommit(EmptyCommitKind::AcquireNoop),
            OutcomeKind::Held,
            OutcomeKind::Conflict,
            OutcomeKind::InvariantBreach,
        ] {
            assert!(!outcome_guard(o).is_empty());
        }
        use PlanKind::*;
        for k in [
            AcquireSnapshotReloadReject, AcquireProceed, AcquireResume, AcquireReject,
            SignPinFresh, SignPinReentry, SignPersist, SignDefectAbort,
            InboxSyntheticBeginInsert, OfflineAckCommit, OfflineAckUnstampedAbort,
            OfflineAckRefused, SendIntent, SendIntentSignerRefusedAudit, Record,
            ApplyAcceptedOnlineIssuance, ApplyRejectedPreSent, ApplyErrorRetryable,
            KvtAdvanceFromSent, FinalizeAck, PreAcquireTerminalise, RefusalTerminalise,
            EscalateShiftToManualRecon, Audit,
        ] {
            assert!(!plan_guard(k).is_empty());
            // every plan must be mapped in at least one (phase, outcome) triple
            let mapped = [
                P1Acquire, P1Snapshot, FBegin, P2SignPin, P4SignPersist, P3Abort, P5OfflineAck,
                P6PreCommit, P6Committed, P7RWireRefused, P8Record, P9Apply, P10bKvt,
                P10cFinalize, PZ1aQuiescenceFinalize, Refusal, Escalation, AnyAudit,
            ]
            .iter()
            .any(|&ph| {
                [
                    OutcomeKind::Applied,
                    OutcomeKind::SendIntentCommitted,
                    OutcomeKind::EmptyCommit(EmptyCommitKind::AcquireNoop),
                    OutcomeKind::EmptyCommit(EmptyCommitKind::SignPersistCasNotApplied),
                    OutcomeKind::EmptyCommit(EmptyCommitKind::SendStateConflict),
                    OutcomeKind::EmptyCommit(EmptyCommitKind::FinalizeAlreadyAcked),
                    OutcomeKind::EmptyCommit(EmptyCommitKind::ApplyStaleGeneration),
                    OutcomeKind::EmptyCommit(EmptyCommitKind::PreAcquireNotNew),
                    OutcomeKind::EmptyCommit(EmptyCommitKind::AcquireSnapshotRejectLoserNoop),
                    OutcomeKind::Held,
                    OutcomeKind::Conflict,
                ]
                .iter()
                .any(|&oc| matrix(ph, k, oc).is_some())
            });
            assert!(mapped, "plan {} is mapped nowhere in the matrix", plan_guard(k));
        }
    }

    /// Round-10 blocker 2: four stage outcomes are NOT terminal — a mandatory second commit
    /// (`RefusalTerminalise`) follows, and that is its own crash boundary.
    #[test]
    fn stage_outcomes_that_require_a_second_commit() {
        assert_eq!(
            matrix(
                Phase::P4SignPersist,
                PlanKind::SignPersist,
                OutcomeKind::EmptyCommit(EmptyCommitKind::SignPersistCasNotApplied)
            ),
            Some(Continuation::ThenRefusalTerminalise),
            "stage_sign.rs:593-596 returns Err -> inline.rs:861-866 terminalises (doc ABORTED)"
        );
        assert_eq!(
            matrix(Phase::P3Abort, PlanKind::SignDefectAbort, OutcomeKind::Applied),
            Some(Continuation::ThenRefusalTerminalise),
            "best-effort first commit; the sign error still reaches the mandatory terminalise"
        );
        for p in [PlanKind::OfflineAckUnstampedAbort, PlanKind::OfflineAckRefused] {
            assert_eq!(
                matrix(Phase::P5OfflineAck, p, OutcomeKind::Applied),
                Some(Continuation::ThenRefusalTerminalise),
                "inline.rs:898-904 performs a SEPARATE terminalise commit"
            );
        }
        // …and the happy offline ack IS terminal.
        assert_eq!(
            matrix(Phase::P5OfflineAck, PlanKind::OfflineAckCommit, OutcomeKind::Applied),
            Some(Continuation::TerminalSuccess)
        );
    }

    /// ROUND-11 BLOCKER 4: a best-effort store `Err` must NOT cancel the mandatory second
    /// commit. `StoreError` is not an `ApplyOutcome`, so the matrix alone could not say this —
    /// `store_err_disposition` does, and the executor obeys it.
    #[test]
    fn best_effort_abort_failure_still_terminalises() {
        assert_eq!(
            store_err_disposition(PlanKind::SignDefectAbort),
            StoreErrDisposition::SwallowAndContinue
        );
        let g = FakeOwnedGuard;
        let tok_ok = AdapterLeaseToken::minted_by_adapter(&g, FiscalNumber(42));
        let tok_f = AdapterLeaseToken::minted_by_adapter(&g, FiscalNumber(42));
        // (a) the abort tx SUCCEEDS (as an empty commit) ⇒ terminalise follows
        let ok = CompatibilityExecutor {
            store: FakeStore::default(),
            dps: FakeDps { ok: true, calls: AtomicUsize::new(0) },
        };
        let out = block_on(ok.run_sign_defect_abort_lane(FnLeaseProof::of(&tok_ok), FiscalNumber(42), REQ, DOC)).unwrap();
        assert!(matches!(out.outcome, ApplyOutcome::Applied(_)));
        assert_eq!(out.continuation, Continuation::TerminalRefusal);
        assert_eq!(ok.store.terminalises.load(Ordering::SeqCst), 1);

        // (b) the abort tx FAILS ⇒ the error is swallowed and the terminalise STILL runs
        let failing = CompatibilityExecutor {
            store: FakeStore { abort_errs: true, ..Default::default() },
            dps: FakeDps { ok: true, calls: AtomicUsize::new(0) },
        };
        let out = block_on(failing.run_sign_defect_abort_lane(FnLeaseProof::of(&tok_f), FiscalNumber(42), REQ, DOC))
            .expect("a swallowed best-effort failure must not abort the command");
        assert!(matches!(out.outcome, ApplyOutcome::Applied(_)));
        assert_eq!(out.continuation, Continuation::TerminalRefusal);
        assert_eq!(
            failing.store.terminalises.load(Ordering::SeqCst),
            1,
            "the MANDATORY terminalise runs even though the best-effort abort failed"
        );
    }

    /// Round-11 blocker 2: the wildcard arms are gone — foreign kinds are illegal again.
    #[test]
    fn empty_commit_kinds_are_not_interchangeable() {
        // (PZ1a, FinalizeAck, EmptyCommit(AcquireNoop)) used to be "legal" via `EmptyCommit(_)`.
        assert!(matrix(
            Phase::PZ1aQuiescenceFinalize,
            PlanKind::FinalizeAck,
            OutcomeKind::EmptyCommit(EmptyCommitKind::AcquireNoop)
        )
        .is_none());
        assert!(matrix(
            Phase::P3Abort,
            PlanKind::SignDefectAbort,
            OutcomeKind::EmptyCommit(EmptyCommitKind::SendStateConflict)
        )
        .is_none());
        // …while the LIVE kinds remain mapped.
        assert_eq!(
            matrix(
                Phase::P3Abort,
                PlanKind::SignDefectAbort,
                OutcomeKind::EmptyCommit(EmptyCommitKind::SignAbortTransitionNoop)
            ),
            Some(Continuation::ThenRefusalTerminalise)
        );
        assert_eq!(
            matrix(
                Phase::PZ1aQuiescenceFinalize,
                PlanKind::FinalizeAck,
                OutcomeKind::EmptyCommit(EmptyCommitKind::FinalizeAlreadyAcked)
            ),
            Some(Continuation::SwallowedRetryRead)
        );
        // and every EmptyCommitKind is covered by its own exhaustive guard
        for k in [
            EmptyCommitKind::AcquireNoop,
            EmptyCommitKind::AcquireSnapshotRejectLoserNoop,
            EmptyCommitKind::PreAcquireNotNew,
            EmptyCommitKind::SignPersistCasNotApplied,
            EmptyCommitKind::SignAbortTransitionNoop,
            EmptyCommitKind::SendDocumentMissing,
            EmptyCommitKind::SendStateConflict,
            EmptyCommitKind::SendOfflineDocRoutedOnline,
            EmptyCommitKind::SendSignedArtifactMissing,
            EmptyCommitKind::SendEnvelopeBuildFailed,
            EmptyCommitKind::ApplyStaleGeneration,
            EmptyCommitKind::FinalizeAlreadyAcked,
            EmptyCommitKind::FinalizeStateConflict,
            EmptyCommitKind::FinalizeDocumentMissing,
        ] {
            assert!(!empty_kind_guard(k).is_empty());
        }
    }

    /// Round-11 blocker 3: an intake `Noop` resolves against the LEDGER — it is neither
    /// progress nor a refusal.
    #[test]
    fn intake_noop_resolves_against_the_ledger() {
        assert_eq!(
            matrix(
                Phase::P1Acquire,
                PlanKind::AcquireProceed,
                OutcomeKind::EmptyCommit(EmptyCommitKind::AcquireNoop)
            ),
            Some(Continuation::ResolveAgainstLedger)
        );
        assert_eq!(
            matrix(
                Phase::P1Snapshot,
                PlanKind::AcquireSnapshotReloadReject,
                OutcomeKind::EmptyCommit(EmptyCommitKind::AcquireSnapshotRejectLoserNoop)
            ),
            Some(Continuation::ResolveAgainstLedger)
        );
    }

    /// Round-10 blocker 4: recompute is legal ONLY before tx D commits.
    #[test]
    fn recompute_is_pre_marker_only() {
        assert_eq!(
            matrix(Phase::P6PreCommit, PlanKind::SendIntent, OutcomeKind::Conflict),
            Some(Continuation::RecomputeOnce)
        );
        // Round-11: post-marker Conflict is NOT a retry AND NOT a breach — ownership of the
        // resolution passes to P8/P9, boot recovery or the operator.
        assert_eq!(
            matrix(Phase::P6Committed, PlanKind::SendIntent, OutcomeKind::Conflict),
            Some(Continuation::PostMarkerResolutionOwned),
            "post-CALL_STARTED: never a retry (§5.4), but not an InvariantBreach either"
        );
        assert_ne!(
            matrix(Phase::P6Committed, PlanKind::SendIntent, OutcomeKind::Conflict),
            Some(Continuation::RecomputeOnce)
        );
    }

    /// The production-shaped future must be `Send` (the fakes above are single-threaded, so
    /// this asserts it against `Send + Sync` port types instead).
    #[test]
    fn production_shaped_future_is_send() {
        struct SendStore;
        impl StorePort for SendStore {
            async fn load_view(&self, _f: FiscalNumber) -> Result<LegacyFnStateView, StoreError> {
                Ok(LegacyFnStateView::default())
            }
            async fn apply(
                &self,
                _p: Phase,
                _plan: TransitionPlanV1,
            ) -> Result<ApplyOutcome, StoreError> {
                Ok(ApplyOutcome::Applied(AppliedFacts { server_fiscal_no: None }))
            }
        }
        struct SendDps;
        impl RawDpsPort for SendDps {
            async fn submit(&self, _e: &BoundSignedEnvelope) -> Result<WireReply, PortRefusal> {
                Ok(WireReply(0))
            }
            async fn probe(&self, _q: &ProbeQuery) -> Result<ProbeReply, PortRefusal> {
                Ok(ProbeReply(0))
            }
        }
        fn assert_send<T: Send>(_t: &T) {}
        let ex = CompatibilityExecutor { store: SendStore, dps: SendDps };
        let guard = FakeOwnedGuard;
        let token = AdapterLeaseToken::minted_by_adapter(&guard, FiscalNumber(1));
        let fut = ex.run_send_lane(FnLeaseProof::of(&token), FiscalNumber(1), facts(), envelope());
        assert_send(&fut);
        drop(fut);
    }
}
