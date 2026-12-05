//! CS-4 port + capability skeleton for spec #6 — **compiled proof of the normative shape**.
//!
//! Build & run (pinned toolchain 1.95.0, no Cargo project, no dependencies):
//! ```text
//! rustc --edition 2021 --test docs/superpowers/specs/2026-08-27-spec6-port-skeleton.rs -o /tmp/skel && /tmp/skel
//! ```
//! Teeth are MEASURED, not claimed (rev 14): `2026-08-27-spec6-port-skeleton.measure.py` deletes
//! and swaps every matrix cell, applies the executor mutations and runs the compile-fail probes.
//! The numbers quoted in spec §9 R6-17b are that script's output.
//!
//! ## What this artifact DOES prove
//! 1. the port traits are generic-AFIT and compile (no `dyn`, no boxing, no `async-trait`);
//! 2. the §6.1 capability flow type-checks END TO END: receipt → `AuthorizedSubmission`
//!    → consumed by `submit_authorized` → sealed `AttemptObservationFacts` → CONSUMED by
//!    `into_cas_tuple()` (binding fields included) → `Record`;
//! 3. the sealed values are sealed per MODULE: they live in the private `delivery` module, so
//!    neither the executor nor a sibling module can fabricate them (compile-fail probes in the
//!    measure script; rev 13 declared them at the crate root, where every module could);
//! 4. coherence is enforced BEFORE the wire: a wrong-document / wrong-hash / wrong-binding
//!    receipt, or an envelope that is not the one authorized, refuses with **zero wire calls**;
//! 5. the ONLY plan constructible from a post-marker refusal is the inbox terminalise;
//! 6. a wrong-FN lease yields a TYPED refusal (not a panic) with zero store writes, in BOTH
//!    public lanes;
//! 7. the executor BRANCHES on the §5.1.3 matrix value at every apply, and obeys §5.1.1a on a
//!    store `Err` — the two lanes implemented here are driven through refusal, replay, conflict,
//!    breach, unmapped and store-failure scripts;
//! 8. `matrix()` equals the spec table cell for cell, and nothing else is mapped (a full sweep
//!    over every `(phase, plan, outcome)` triple against a second, independent copy);
//! 9. the production-shaped executor future is `Send`.
//!
//! ## What it does NOT prove (stated so the artifact is not over-read)
//! - that the real store/DPS adapters behave correctly — that is the twin-DB harness (§7.2);
//! - the continuations of phases that have no lane here (P1, P2, P4, P5, P9, P10, PZ-1a,
//!   escalation, audit): those cells are pinned by double entry only (item 8), not by behaviour;
//! - cross-crate unforgeability of the lease proof: **Rust cannot express it** (§2.5 says so
//!   plainly and relies on the adapter + R6-16 instead);
//! - the store's SQL, triggers, or crash boundaries (Appendix A + the harness own those).
#![forbid(unsafe_code)]

use std::future::Future;

/// A closed enum whose variant list is written ONCE: the type, `ALL` and `name()` are generated
/// from the same tokens and cannot drift apart. Rev 13 kept hand-written variant lists inside
/// the tests; `ApplyHeldTransient` was missing from one of them, so its only matrix cell could
/// be deleted with every test green.
macro_rules! closed_enum {
    ($(#[$meta:meta])* pub enum $name:ident { $($(#[$vmeta:meta])* $variant:ident),+ $(,)? }) => {
        $(#[$meta])*
        #[derive(Clone, Copy, PartialEq, Eq, Debug)]
        pub enum $name { $($(#[$vmeta])* $variant),+ }
        impl $name {
            pub const ALL: &'static [$name] = &[$($name::$variant),+];
            pub fn name(self) -> &'static str {
                match self { $($name::$variant => stringify!($variant)),+ }
            }
        }
    };
}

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
    /// The store reported a breach — STOP/RMR, never a silently accepted success.
    Breach { phase: Phase, plan: PlanKind },
    /// The triple is not in §5.1.3 — an unmapped triple is itself an invariant breach.
    Unmapped { phase: Phase, plan: PlanKind, outcome: OutcomeKind },
    /// The matrix returned a continuation this lane has no behaviour for. Reachable only if
    /// the matrix and the lane disagree — the executor refuses instead of guessing.
    LaneCannotHonour { phase: Phase, plan: PlanKind, continuation: Continuation },
    /// A store `Err` whose §5.1.1a disposition is `Propagate`.
    Store(String),
}

// ═══ §2.5 lease proof — borrows the REAL guard ═════════════════════════════════════
// The engine is generic over the guard TYPE, so it borrows whatever the adapter holds
// (`tokio::sync::OwnedMutexGuard<()>` in production) while naming no tokio type itself.
// `mint; drop(guard); use` fails to compile (E0505 — probe S07 in the measure script).
pub struct AdapterLeaseToken<'g, G: ?Sized> {
    guard: &'g G,
    fn_id: FiscalNumber,
}
impl<'g, G: ?Sized> AdapterLeaseToken<'g, G> {
    /// Adapter-side. Cross-crate unforgeability is NOT expressible in Rust (stated, not
    /// claimed): any code holding a borrow of any value can mint a token for any FN. The
    /// LIFETIME is enforced by this borrow; WHO mints is enforced by R6-16's scan.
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

// ═══ §5.1 plan / outcome (a REDUCED stand-in subset, not a verbatim copy of §5.1.2) ═
#[derive(Debug)]
pub struct SendIntentFacts {
    pub request: RequestId,
    pub document: DocumentId,
    pub envelope_hash: EnvelopeHash,
    pub binding: DpsProtocolBinding,
}
/// Rev 14: no `abort_dangling` field. The live envelope sweeps a dangling `PREPARED`/`SIGNED`
/// doc of the same request UNCONDITIONALLY, by SQL predicate (`inline.rs:408-411`); a plan
/// field could only restate what the store will find, and an adapter that obeyed it would
/// change behaviour. What the sweep did is reported back in `AppliedFacts` (§5.1.1).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RefusalTerminalisePlan {
    pub request: RequestId,
    pub event: &'static str,
    pub code: &'static str,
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
}

closed_enum! {
    /// All 25 plan kinds (§5.1). `matrix()` and `store_err_disposition()` match this enum with
    /// NO wildcard — adding a variant fails to compile until it is mapped in both.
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
}

impl TransitionPlanV1 {
    pub fn kind(&self) -> PlanKind {
        match self {
            Self::SendIntent(_) => PlanKind::SendIntent,
            Self::Record(_) => PlanKind::Record,
            Self::RefusalTerminalise(_) => PlanKind::RefusalTerminalise,
            Self::SignDefectAbort { .. } => PlanKind::SignDefectAbort,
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

/// What a lane returns: the LAST outcome it applied and the continuation the matrix assigned
/// it. A lane never returns `ThenRefusalTerminalise`: when the matrix owes a second commit the
/// lane RUNS it and returns the terminalise's own step (rev 14 — rev 13 ran it in one lane and
/// merely returned it in another).
#[derive(Debug)]
pub struct CommandStep {
    pub outcome: ApplyOutcome,
    pub continuation: Continuation,
}

closed_enum! {
    /// §5.1.1 — one arm per LIVE empty-commit branch (Appendix A.2). Twenty.
    pub enum EmptyCommitKind {
        AcquireNoop,
        AcquireSnapshotRejectLoserNoop,
        PreAcquireNotNew,
        SignPersistCasNotApplied,
        /// stage_sign.rs:833-852 — the q5u abort's own tx when the PREPARED→ABORTED transition
        /// is not `Applied`.
        SignAbortTransitionNoop,
        // The six live `PinResult` refusals (stage_sign.rs:278/:282/:305/:321/:346/:389); each
        // commits EMPTY and the stage's `Err` reaches the `INLINE_SIGN_FAIL` terminalise.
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
closed_enum! {
    /// The payload-free shape of `ApplyOutcome`; `OutcomeKind::all()` is expanded from it.
    pub enum OutcomeTag {
        Applied,
        SendIntentCommitted,
        EmptyCommit,
        Held,
        Conflict,
        InvariantBreach,
    }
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
impl OutcomeKind {
    pub fn tag(self) -> OutcomeTag {
        match self {
            Self::Applied => OutcomeTag::Applied,
            Self::SendIntentCommitted => OutcomeTag::SendIntentCommitted,
            Self::EmptyCommit(_) => OutcomeTag::EmptyCommit,
            Self::Held => OutcomeTag::Held,
            Self::Conflict => OutcomeTag::Conflict,
            Self::InvariantBreach => OutcomeTag::InvariantBreach,
        }
    }
    /// Every outcome kind, expanded from the two generated lists. Both matches (`tag` above and
    /// the one below) are exhaustive, so a new outcome cannot be added without appearing here.
    pub fn all() -> Vec<OutcomeKind> {
        let mut v = Vec::new();
        for &t in OutcomeTag::ALL {
            match t {
                OutcomeTag::Applied => v.push(Self::Applied),
                OutcomeTag::SendIntentCommitted => v.push(Self::SendIntentCommitted),
                OutcomeTag::EmptyCommit => {
                    v.extend(EmptyCommitKind::ALL.iter().map(|&k| Self::EmptyCommit(k)))
                }
                OutcomeTag::Held => v.push(Self::Held),
                OutcomeTag::Conflict => v.push(Self::Conflict),
                OutcomeTag::InvariantBreach => v.push(Self::InvariantBreach),
            }
        }
        v
    }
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

closed_enum! {
    /// §5.1.3 — the matrix is keyed on (PHASE, plan, outcome): the same (plan, outcome) pair has
    /// different continuations in different phases (`FinalizeAck + StateConflict` is structural
    /// drift at P10c but a swallowed re-read inside the Z-quiescence pass).
    ///
    /// Rev 14: there is no `P6Committed`. Nothing ever applied a plan in that phase; after the
    /// marker the plans are `RefusalTerminalise` (P7-R), `Record` (P8) and `Apply*` (P9), each
    /// with its own rows.
    pub enum Phase {
        P1Acquire,
        P1Snapshot,
        FBegin,
        P2SignPin,
        P4SignPersist,
        P3Abort,
        P5OfflineAck,
        P6PreCommit,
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
}

closed_enum! {
    pub enum Continuation {
        Advance,
        TerminalSuccess,
        TerminalRefusal,
        /// The stage outcome is NOT terminal — the live path performs a SECOND, mandatory
        /// commit (`RefusalTerminalise`) afterwards, which is its own crash boundary (A.3).
        ThenRefusalTerminalise,
        /// Rev 14 (audit round 12, B2): success-shaped `202 IN_PROGRESS`, NO inbox write — the
        /// row stays `PROCESSING` and boot / convergence / the operator own the rest
        /// (`inline.rs:955-978`). It is neither a refusal nor terminal success.
        AnswerInProgress,
        /// P10c only: `terminalise_inbox("INLINE_ADVANCE_DRIFT")` over an ISSUED doc — the
        /// intentional audited divergence (`inline.rs:1092-1112`).
        StructuralDrift,
        SwallowedRetryRead,
        /// A `Noop` / `NotNew` on a row this command does NOT hold: read the ledger and answer
        /// from it; never touch the (foreign) lease (`inline.rs:825-850`, `:819`).
        ResolveAgainstLedger,
        /// Rev 14 (audit round 12, B1): the same ledger read, by a command that DOES hold the
        /// inbox lease (`inline.rs:979-1016`): `Ok` ⇒ answer from the ledger, no write; a
        /// TERMINAL verdict ⇒ `RefusalTerminalise{INLINE_RESOLVE_TERMINAL}`; unknown truth ⇒ no
        /// write, the lease is left `PROCESSING` on purpose (never a false `REJECTED`).
        ResolveReplay,
    }
}

closed_enum! {
    /// §5.1.1a — a `StoreError` is NOT an `ApplyOutcome`, so the matrix cannot say what the
    /// command owes after a plan's transaction failed outright. This table does, and like the
    /// matrix it is keyed on the phase (rev 14: `FinalizeAck` differs between P10c and PZ-1a).
    pub enum StoreErrDisposition {
        /// Logged; the command CONTINUES as if the commit had succeeded (best-effort sites).
        SwallowAndContinue,
        /// The inbox is still `NEW` (the failed envelope rolled back, or never leased it) ⇒
        /// `PreAcquireTerminalise`, which itself can answer `NotNew` ⇒ `ResolveAgainstLedger`.
        ThenPreAcquireTerminalise,
        /// The inbox is `PROCESSING` and ours ⇒ the mandatory `RefusalTerminalise`.
        ThenRefusalTerminalise,
        /// Post-issuance: never a blind terminalise — `ResolveReplay` (`inline.rs:1113-1143`).
        ThenResolveReplay,
        /// No compensating commit exists — the error propagates to the caller as it is.
        Propagate,
    }
}
pub fn store_err_disposition(phase: Phase, plan: PlanKind) -> StoreErrDisposition {
    use PlanKind as P;
    use StoreErrDisposition::*;
    match plan {
        // stage_sign.rs:537 — the whole Result is matched only for logging (:855-879); the
        // original sign error proceeds to the mandatory terminalise regardless.
        P::SignDefectAbort => SwallowAndContinue,
        // stage_acquire's envelope rolls back ⇒ the inbox is still NEW ⇒ inline.rs:803-821
        // `terminalise_inbox_pre_acquire("INLINE_ACQUIRE_ERROR")`.
        P::AcquireSnapshotReloadReject
        | P::AcquireProceed
        | P::AcquireResume
        | P::AcquireReject => ThenPreAcquireTerminalise,
        // inline.rs:861-867 — "INLINE_SIGN_FAIL".
        P::SignPinFresh | P::SignPinReentry | P::SignPersist => ThenRefusalTerminalise,
        // The offline ack runs INSIDE dispatch_post_sign ⇒ inline.rs:870-880
        // "INLINE_DISPATCH_ERROR" (not INLINE_OFFLINE_REFUSED, which is the typed refusal).
        P::OfflineAckCommit | P::OfflineAckUnstampedAbort | P::OfflineAckRefused => {
            ThenRefusalTerminalise
        }
        // inline.rs:909-915 — "INLINE_SEND_ERROR", for every `Err` out of stage_send.
        P::SendIntent
        | P::SendIntentSignerRefusedAudit
        | P::Record
        | P::ApplyAcceptedOnlineIssuance
        | P::ApplyRejectedPreSent
        | P::ApplyErrorRetryable
        | P::ApplyHeldTransient => ThenRefusalTerminalise,
        // inline.rs:362-372 swallows the escalation's `Err` into the drift CODE; the
        // "INLINE_Z_SHIFT_REJECT" terminalise at :944 still runs.
        P::EscalateShiftToManualRecon => ThenRefusalTerminalise,
        // The receipt is ISSUED: inline.rs:1113-1143 resolves against the ledger and
        // terminalises only on a terminal verdict.
        P::KvtAdvanceFromSent => ThenResolveReplay,
        P::FinalizeAck => match phase {
            // The Z-quiescence pass runs pre-acquire (inbox NEW): inline.rs:1880-1896
            // `terminalise_inbox_pre_acquire("INLINE_Z_QUIESCENCE_ERROR")`.
            Phase::PZ1aQuiescenceFinalize => ThenPreAcquireTerminalise,
            _ => ThenResolveReplay,
        },
        // inline.rs:1700-1702 — `?`; the PARENT's inbox row is still NEW and stays NEW.
        P::InboxSyntheticBeginInsert => Propagate,
        // The terminalisers have nothing after them (inline.rs:469-483, "inbox row NOT
        // terminalised"; the pre-acquire one propagates through `?`).
        P::PreAcquireTerminalise | P::RefusalTerminalise => Propagate,
        // The plan-level default is the PROPAGATING sites (dispatch.rs:226 → inline.rs:877,
        // backlog_drain.rs:2493 → inline.rs:944). The swallowing sites (A.4 rows 1-5) carry
        // `AuditPlan.swallow_errors = true`, which the executor checks first.
        P::Audit => ThenRefusalTerminalise,
    }
}

/// §5.1.3, executable. `None` ⇒ the spec calls the triple an `InvariantBreach`.
///
/// The outer match covers every `PlanKind` with **no wildcard**. The inner matches end in
/// `_ => None`, which is correct ("illegal here" IS `None`); that the mapped set is EXACTLY the
/// spec table — nothing missing, nothing extra — is pinned by `matrix_is_exactly_the_spec_table`.
pub fn matrix(phase: Phase, plan: PlanKind, outcome: OutcomeKind) -> Option<Continuation> {
    use Continuation as C;
    use EmptyCommitKind as E;
    use OutcomeKind as O;
    use Phase as F;
    use PlanKind as P;

    // No `InvariantBreach` short-circuit: a breach is resolved by `resolve()`, which REFUSES it.
    match plan {
        P::AcquireSnapshotReloadReject => match (phase, outcome) {
            (F::P1Snapshot, O::Applied) => Some(C::TerminalRefusal),
            (F::P1Snapshot, O::EmptyCommit(E::AcquireSnapshotRejectLoserNoop)) => {
                Some(C::ResolveAgainstLedger)
            }
            _ => None,
        },
        // Rev 14: no `Conflict → RecomputeOnce` here, at P2 or at P6. In CS-4 the live stage
        // guards still decide in-tx (§4); every in-tx result has a typed outcome and a row.
        P::AcquireProceed => match (phase, outcome) {
            (F::P1Acquire, O::Applied) => Some(C::Advance),
            (F::P1Acquire, O::EmptyCommit(E::AcquireNoop)) => Some(C::ResolveAgainstLedger),
            _ => None,
        },
        P::AcquireResume => match (phase, outcome) {
            (F::P1Acquire, O::Applied) => Some(C::Advance),
            (F::P1Acquire, O::EmptyCommit(E::AcquireNoop)) => Some(C::ResolveAgainstLedger),
            _ => None,
        },
        // Self-contained: inbox REJECTED + audit ride in the stage's own tx (inline.rs:852-856
        // maps only — no second commit).
        P::AcquireReject => match (phase, outcome) {
            (F::P1Acquire, O::Applied) => Some(C::TerminalRefusal),
            _ => None,
        },
        P::SignPinFresh => match (phase, outcome) {
            (F::P2SignPin, O::Applied) => Some(C::Advance),
            (F::P2SignPin, O::EmptyCommit(E::SignPinRowMissing)) => Some(C::ThenRefusalTerminalise),
            (F::P2SignPin, O::EmptyCommit(E::SignPinStateConflict)) => Some(C::ThenRefusalTerminalise),
            (F::P2SignPin, O::EmptyCommit(E::SignPinD5GateBlocked)) => Some(C::ThenRefusalTerminalise),
            (F::P2SignPin, O::EmptyCommit(E::SignPinSnapshotIdMismatch)) => Some(C::ThenRefusalTerminalise),
            (F::P2SignPin, O::EmptyCommit(E::SignPinNodeStateMissing)) => Some(C::ThenRefusalTerminalise),
            (F::P2SignPin, O::EmptyCommit(E::SignPinLost)) => Some(C::ThenRefusalTerminalise),
            _ => None,
        },
        P::SignPinReentry => match (phase, outcome) {
            (F::P2SignPin, O::Applied) => Some(C::Advance),
            (F::P2SignPin, O::EmptyCommit(E::SignPinRowMissing)) => Some(C::ThenRefusalTerminalise),
            (F::P2SignPin, O::EmptyCommit(E::SignPinStateConflict)) => Some(C::ThenRefusalTerminalise),
            (F::P2SignPin, O::EmptyCommit(E::SignPinD5GateBlocked)) => Some(C::ThenRefusalTerminalise),
            (F::P2SignPin, O::EmptyCommit(E::SignPinSnapshotIdMismatch)) => Some(C::ThenRefusalTerminalise),
            (F::P2SignPin, O::EmptyCommit(E::SignPinNodeStateMissing)) => Some(C::ThenRefusalTerminalise),
            (F::P2SignPin, O::EmptyCommit(E::SignPinLost)) => Some(C::ThenRefusalTerminalise),
            _ => None,
        },
        // The CAS-not-applied branch commits an EMPTY tx and THEN the stage returns Err
        // (stage_sign.rs:593-596) ⇒ inline.rs:861-867's mandatory terminalise.
        P::SignPersist => match (phase, outcome) {
            (F::P4SignPersist, O::Applied) => Some(C::Advance),
            (F::P4SignPersist, O::EmptyCommit(E::SignPersistCasNotApplied)) => {
                Some(C::ThenRefusalTerminalise)
            }
            _ => None,
        },
        // Best-effort FIRST commit; the original sign error continues to the mandatory
        // terminalise regardless of Applied / EmptyCommit / Err.
        P::SignDefectAbort => match (phase, outcome) {
            (F::P3Abort, O::Applied) => Some(C::ThenRefusalTerminalise),
            (F::P3Abort, O::EmptyCommit(E::SignAbortTransitionNoop)) => {
                Some(C::ThenRefusalTerminalise)
            }
            _ => None,
        },
        P::InboxSyntheticBeginInsert => match (phase, outcome) {
            (F::FBegin, O::Applied) => Some(C::Advance),
            // inline.rs:1705-1715 — 503 OFFLINE_SESSION_BEGIN_PENDING, no write.
            (F::FBegin, O::Conflict) => Some(C::TerminalRefusal),
            _ => None,
        },
        P::OfflineAckCommit => match (phase, outcome) {
            (F::P5OfflineAck, O::Applied) => Some(C::TerminalSuccess),
            _ => None,
        },
        // inline.rs:898-905 performs a SEPARATE terminalise commit afterwards.
        P::OfflineAckUnstampedAbort => match (phase, outcome) {
            (F::P5OfflineAck, O::Applied) => Some(C::ThenRefusalTerminalise),
            _ => None,
        },
        P::OfflineAckRefused => match (phase, outcome) {
            (F::P5OfflineAck, O::Applied) => Some(C::ThenRefusalTerminalise),
            _ => None,
        },
        P::SendIntent => match (phase, outcome) {
            (F::P6PreCommit, O::SendIntentCommitted) => Some(C::Advance),
            // B1: NOT refusals. inline_map.rs:438-441 classifies both as `ResolveReplay`
            // ("the send-stage analog of Noop — NOT a send failure").
            (F::P6PreCommit, O::EmptyCommit(E::SendStateConflict)) => Some(C::ResolveReplay),
            (F::P6PreCommit, O::EmptyCommit(E::SendDocumentMissing)) => Some(C::ResolveReplay),
            // These three surface as `Err` from the stage (stage_send.rs:1900-1907) ⇒
            // inline.rs:913 "INLINE_SEND_ERROR".
            (F::P6PreCommit, O::EmptyCommit(E::SendOfflineDocRoutedOnline)) => {
                Some(C::ThenRefusalTerminalise)
            }
            (F::P6PreCommit, O::EmptyCommit(E::SendSignedArtifactMissing)) => {
                Some(C::ThenRefusalTerminalise)
            }
            (F::P6PreCommit, O::EmptyCommit(E::SendEnvelopeBuildFailed)) => {
                Some(C::ThenRefusalTerminalise)
            }
            _ => None,
        },
        // inline_map.rs:442-444 ⇒ the Reject arm ⇒ inline.rs:951 "INLINE_SEND_REJECT".
        P::SendIntentSignerRefusedAudit => match (phase, outcome) {
            (F::P6PreCommit, O::Applied) => Some(C::ThenRefusalTerminalise),
            _ => None,
        },
        P::Record => match (phase, outcome) {
            (F::P8Record, O::Applied) => Some(C::Advance),
            // The full-authority CAS miss is `RecordError::AuthorityMismatch`, a HARD error
            // (delivery_reservation.rs:625-629/:716-718): the record envelope rolls back and
            // inline.rs:909-915 terminalises with INLINE_SEND_ERROR. Not a benign drop.
            (F::P8Record, O::Conflict) => Some(C::ThenRefusalTerminalise),
            _ => None,
        },
        // Rev 14: the live consumer NEVER inspects `applied` — stage_send.rs:1992-1993 is
        // `Ok(_) => {}` and the returned outcome is built from the RECORD-TIME decision. A
        // stale-generation no-op therefore continues exactly like `Applied` for the same plan.
        P::ApplyAcceptedOnlineIssuance => match (phase, outcome) {
            (F::P9Apply, O::Applied) => Some(C::Advance),
            (F::P9Apply, O::EmptyCommit(E::ApplyStaleGeneration)) => Some(C::Advance),
            _ => None,
        },
        // inline.rs:925-953: shift-class ⇒ escalate, then "INLINE_Z_SHIFT_REJECT"; otherwise
        // "INLINE_SEND_REJECT".
        P::ApplyRejectedPreSent => match (phase, outcome) {
            (F::P9Apply, O::Applied) => Some(C::ThenRefusalTerminalise),
            (F::P9Apply, O::EmptyCommit(E::ApplyStaleGeneration)) => Some(C::ThenRefusalTerminalise),
            _ => None,
        },
        // B2: inline_map.rs:432 — `ErrorRetryable ⇒ InProgress`. No terminalise.
        P::ApplyErrorRetryable => match (phase, outcome) {
            (F::P9Apply, O::Applied) => Some(C::AnswerInProgress),
            (F::P9Apply, O::EmptyCommit(E::ApplyStaleGeneration)) => Some(C::AnswerInProgress),
            _ => None,
        },
        // The DOMINANT live apply family: `Err(HeldNotAutoRelease)` rolls the apply tx back and
        // stage_send.rs:1997-1998 swallows exactly that error; the record-time decision is
        // `Routed{ErrorRetryable}` ⇒ InProgress. STOP was written by the RECORD tx.
        P::ApplyHeldTransient => match (phase, outcome) {
            (F::P9Apply, O::Held) => Some(C::AnswerInProgress),
            (F::P9Apply, O::EmptyCommit(E::ApplyStaleGeneration)) => Some(C::AnswerInProgress),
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
            (F::P10cFinalize, O::EmptyCommit(E::FinalizeStateConflict)) => Some(C::StructuralDrift),
            (F::P10cFinalize, O::EmptyCommit(E::FinalizeDocumentMissing)) => Some(C::StructuralDrift),
            (F::PZ1aQuiescenceFinalize, O::Applied) => Some(C::Advance),
            (F::PZ1aQuiescenceFinalize, O::EmptyCommit(E::FinalizeAlreadyAcked)) => {
                Some(C::SwallowedRetryRead)
            }
            (F::PZ1aQuiescenceFinalize, O::EmptyCommit(E::FinalizeStateConflict)) => {
                Some(C::SwallowedRetryRead)
            }
            (F::PZ1aQuiescenceFinalize, O::EmptyCommit(E::FinalizeDocumentMissing)) => {
                Some(C::SwallowedRetryRead)
            }
            _ => None,
        },
        P::PreAcquireTerminalise => match (phase, outcome) {
            (F::Refusal, O::Applied) => Some(C::TerminalRefusal),
            // Every live NotNew site resolves against the ledger, which can legally answer 200
            // (inline.rs:688/710/819/1801/1818/1877/1894/1916/1936 — nine sites).
            (F::Refusal, O::EmptyCommit(E::PreAcquireNotNew)) => Some(C::ResolveAgainstLedger),
            _ => None,
        },
        P::RefusalTerminalise => match (phase, outcome) {
            (F::Refusal, O::Applied) => Some(C::TerminalRefusal),
            (F::P7RWireRefused, O::Applied) => Some(C::TerminalRefusal),
            _ => None,
        },
        // Rev 14: `Applied` only. "Already escalated" is a PRE-READ short-circuit that issues no
        // plan (backlog_drain.rs:2467-2470), and a non-Applied CAS is an `Err`, i.e. a store
        // failure (§5.1.1a) — neither is an `ApplyOutcome::Conflict`.
        P::EscalateShiftToManualRecon => match (phase, outcome) {
            (F::Escalation, O::Applied) => Some(C::ThenRefusalTerminalise),
            _ => None,
        },
        P::Audit => match (phase, outcome) {
            (F::AnyAudit, O::Applied) => Some(C::Advance),
            _ => None,
        },
    }
}

/// tx E's CAS key. Public data — it is what the adapter binds; the AUTHORITY to produce one is
/// the sealed `AttemptObservationFacts` it is consumed from.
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

// ═══ §6.1 the delivery module — the ONLY place the sealed values can be built ══════
// Private module: its `pub` types are re-exported below, but their FIELDS are private to this
// module, so the executor (at the crate root) and every sibling module can hold, move and
// consume them — never construct them. Rev 13 declared the three types at the crate root, where
// private fields are visible to every descendant module; fabricating a `Record` with no wire
// call compiled from a sibling module (audit round 12, M2).
mod delivery {
    use super::*;

    /// Proof that ONE wire call was observed for ONE authorized attempt. Non-Clone.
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
    /// cases the marker is durable, so the command owes the inbox terminalise.
    #[derive(Debug)]
    pub enum SubmitRefusedEvent {
        AfterMarkerNoCall(UnobservedStartedFacts),
        AfterMarkerIncoherentReceipt(UnobservedStartedFacts),
    }
    impl SubmitRefusedEvent {
        /// The ONE plan constructor. No reservation/node authority is expressible from this
        /// value. The doc is `SENDING`, which the envelope's dangling-doc sweep excludes
        /// (`inline.rs:410`) — so this terminalise does not abort it.
        pub fn into_inbox_terminalise(self) -> TransitionPlanV1 {
            let (Self::AfterMarkerNoCall(f) | Self::AfterMarkerIncoherentReceipt(f)) = self;
            TransitionPlanV1::RefusalTerminalise(RefusalTerminalisePlan {
                request: f.request,
                event: "INLINE_SEND_ERROR",
                code: "SEND_INTERNAL",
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
    /// constructed ONLY by `authorize_submission` below, and only AFTER the coherence gate.
    pub struct AuthorizedSubmission {
        receipt: SendIntentReceipt,
        envelope: BoundSignedEnvelope,
    }

    /// What tx D + the coherence gate can produce. Only the last variant has a DURABLE marker.
    pub(super) enum AuthorizeOutcome {
        Authorized(AuthorizedSubmission),
        /// tx D returned anything other than the receipt: NO marker exists. The outcome goes
        /// back to the executor UNINTERPRETED — the matrix decides, not this module (rev 13
        /// turned an unmapped outcome into a `StoreError` here, hiding a breach).
        PreMarker(ApplyOutcome),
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
        let expect_doc = facts.document;
        let expect_hash = facts.envelope_hash;
        let expect_binding = facts.binding;
        let outcome = store
            .apply(Phase::P6PreCommit, TransitionPlanV1::SendIntent(facts))
            .await?;
        let receipt = match outcome {
            ApplyOutcome::SendIntentCommitted(r) => r,
            other => return Ok(AuthorizeOutcome::PreMarker(other)),
        };
        // COHERENCE GATE — the marker is ALREADY durable here, so a mismatch is a post-marker
        // refusal, not an early return. Five comparisons: the receipt against the facts
        // (document, hash, binding) and the ENVELOPE against the facts (hash, binding).
        let incoherent = if receipt.document_id != expect_doc {
            Some("receipt document_id mismatch")
        } else if receipt.envelope_hash != expect_hash {
            Some("receipt envelope hash mismatch")
        } else if envelope.hash != expect_hash {
            Some("envelope is not the one authorized (hash)")
        } else if receipt.binding != expect_binding {
            Some("receipt protocol binding mismatch")
        } else if envelope.binding != expect_binding {
            Some("envelope is not the one authorized (binding)")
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

    /// Consumes the capability; the single caller of `RawDpsPort::submit`. There is no second
    /// "echo check" here: the capability cannot exist unless the gate above passed.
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
pub use delivery::{
    AttemptObservationFacts, AuthorizedSubmission, SubmitRefusedEvent, UnobservedStartedFacts,
};

// ═══ the executor ══════════════════════════════════════════════════════════════════
pub struct CompatibilityExecutor<S: StorePort, D: RawDpsPort> {
    pub store: S,
    pub dps: D,
}

/// One trip through the write door: either a matrix-resolved outcome or a store failure.
enum Stepped {
    Resolved(ApplyOutcome, Continuation),
    StoreFailed(StoreError),
}

/// The terminalise every `Err` and every non-replay refusal of the send stage owes
/// (`inline.rs:909-915`).
fn send_error_terminalise(request: RequestId) -> RefusalTerminalisePlan {
    RefusalTerminalisePlan { request, event: "INLINE_SEND_ERROR", code: "SEND_INTERNAL" }
}

impl<S: StorePort, D: RawDpsPort> CompatibilityExecutor<S, D> {
    /// The ONE place a plan meets the store. Every outcome is resolved through the matrix
    /// before the lane sees it; a breach or an unmapped triple never reaches lane code.
    async fn step(&self, phase: Phase, plan: TransitionPlanV1) -> Result<Stepped, EngineRefusal> {
        let kind = plan.kind();
        match self.store.apply(phase, plan).await {
            Ok(out) => {
                let continuation = resolve(phase, kind, out.kind())?;
                Ok(Stepped::Resolved(out, continuation))
            }
            Err(e) => Ok(Stepped::StoreFailed(e)),
        }
    }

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
        let request = facts.request; // Copy scalar, taken BEFORE `facts` moves into the store.
        let authorized = match delivery::authorize_submission(&self.store, facts, envelope).await {
            // tx D failed outright: §5.1.1a decides what the command owes.
            Err(e) => {
                return self
                    .after_store_err(Phase::P6PreCommit, PlanKind::SendIntent, e, request)
                    .await
            }
            Ok(delivery::AuthorizeOutcome::Authorized(a)) => a,
            // The marker is durable ⇒ the command OWES the terminalise.
            Ok(delivery::AuthorizeOutcome::PostMarkerIncoherent(ev)) => {
                return self.consume_post_marker_refusal(ev).await;
            }
            // No marker. The MATRIX decides and the lane branches on its VALUE.
            Ok(delivery::AuthorizeOutcome::PreMarker(out)) => {
                let phase = Phase::P6PreCommit;
                let plan = PlanKind::SendIntent;
                return match resolve(phase, plan, out.kind())? {
                    Continuation::ThenRefusalTerminalise => {
                        self.terminalise(send_error_terminalise(request)).await
                    }
                    // Not a refusal: the caller resolves from the ledger. No write here.
                    Continuation::ResolveReplay => {
                        Ok(CommandStep { outcome: out, continuation: Continuation::ResolveReplay })
                    }
                    continuation => {
                        Err(EngineRefusal::LaneCannotHonour { phase, plan, continuation })
                    }
                };
            }
        };
        match delivery::submit_authorized(&self.dps, authorized).await {
            Err(ev) => self.consume_post_marker_refusal(ev).await,
            Ok(observed) => {
                let phase = Phase::P8Record;
                let plan = TransitionPlanV1::Record(RecordPlanV1 { authority: observed, node_effect: 0 });
                match self.step(phase, plan).await? {
                    Stepped::Resolved(outcome, Continuation::Advance) => {
                        Ok(CommandStep { outcome, continuation: Continuation::Advance })
                    }
                    // The CAS missed AFTER the wire fired: the record envelope rolled back, the
                    // marker is durable, and the live path terminalises (INLINE_SEND_ERROR)
                    // over a doc that rests SENDING. The lane runs that commit itself.
                    Stepped::Resolved(_, Continuation::ThenRefusalTerminalise) => {
                        self.terminalise(send_error_terminalise(request)).await
                    }
                    Stepped::Resolved(_, continuation) => Err(EngineRefusal::LaneCannotHonour {
                        phase,
                        plan: PlanKind::Record,
                        continuation,
                    }),
                    Stepped::StoreFailed(e) => {
                        self.after_store_err(phase, PlanKind::Record, e, request).await
                    }
                }
            }
        }
    }

    /// §5.1.1a in the send lane: what a failed stage commit owes next.
    async fn after_store_err(
        &self,
        phase: Phase,
        plan: PlanKind,
        e: StoreError,
        request: RequestId,
    ) -> Result<CommandStep, EngineRefusal> {
        match store_err_disposition(phase, plan) {
            StoreErrDisposition::ThenRefusalTerminalise => {
                self.terminalise(send_error_terminalise(request)).await
            }
            StoreErrDisposition::Propagate => Err(EngineRefusal::Store(e.0)),
            // No plan of this lane carries these; refusing is the only honest behaviour.
            other @ (StoreErrDisposition::SwallowAndContinue
            | StoreErrDisposition::ThenPreAcquireTerminalise
            | StoreErrDisposition::ThenResolveReplay) => Err(EngineRefusal::Store(format!(
                "{}: disposition {} has no behaviour in the send lane",
                e.0,
                other.name()
            ))),
        }
    }

    /// The ONE consumption of a sealed post-marker refusal — shared by the wire-refused and
    /// the incoherent-receipt paths.
    async fn consume_post_marker_refusal(
        &self,
        ev: SubmitRefusedEvent,
    ) -> Result<CommandStep, EngineRefusal> {
        self.run_terminalise(Phase::P7RWireRefused, ev.into_inbox_terminalise()).await
    }

    async fn terminalise(&self, plan: RefusalTerminalisePlan) -> Result<CommandStep, EngineRefusal> {
        self.run_terminalise(Phase::Refusal, TransitionPlanV1::RefusalTerminalise(plan)).await
    }

    async fn run_terminalise(
        &self,
        phase: Phase,
        plan: TransitionPlanV1,
    ) -> Result<CommandStep, EngineRefusal> {
        let kind = plan.kind();
        match self.step(phase, plan).await? {
            Stepped::Resolved(outcome, Continuation::TerminalRefusal) => {
                Ok(CommandStep { outcome, continuation: Continuation::TerminalRefusal })
            }
            Stepped::Resolved(_, continuation) => {
                Err(EngineRefusal::LaneCannotHonour { phase, plan: kind, continuation })
            }
            // Nothing compensates a failed terminalise (inline.rs:469-483): it propagates.
            Stepped::StoreFailed(e) => Err(EngineRefusal::Store(e.0)),
        }
    }

    /// The q5u lane. The doc-abort commit is BEST-EFFORT — its `Err` is swallowed
    /// (`store_err_disposition`) — and the mandatory terminalise runs REGARDLESS.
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
        let phase = Phase::P3Abort;
        let plan = PlanKind::SignDefectAbort;
        match self.step(phase, TransitionPlanV1::SignDefectAbort { document }).await? {
            Stepped::Resolved(_, Continuation::ThenRefusalTerminalise) => {}
            Stepped::Resolved(_, continuation) => {
                return Err(EngineRefusal::LaneCannotHonour { phase, plan, continuation })
            }
            Stepped::StoreFailed(e) => match store_err_disposition(phase, plan) {
                // Logged; the ORIGINAL sign error continues to the terminalise.
                StoreErrDisposition::SwallowAndContinue => {}
                _ => return Err(EngineRefusal::Store(e.0)),
            },
        }
        // inline.rs:861-867. The client sees 500 SIGN_INTERNAL for a deterministic defect.
        self.terminalise(RefusalTerminalisePlan {
            request,
            event: "INLINE_SIGN_FAIL",
            code: "SIGN_INTERNAL",
        })
        .await
    }
}

/// The executor's legality gate: it (a) rejects `InvariantBreach` outright and (b) RETURNS the
/// continuation, so the executor branches on the VALUE.
fn resolve(
    phase: Phase,
    plan: PlanKind,
    outcome: OutcomeKind,
) -> Result<Continuation, EngineRefusal> {
    if outcome.tag() == OutcomeTag::InvariantBreach {
        return Err(EngineRefusal::Breach { phase, plan });
    }
    matrix(phase, plan, outcome).ok_or(EngineRefusal::Unmapped { phase, plan, outcome })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Mutex;

    /// Stands in for the adapter-owned `tokio::sync::OwnedMutexGuard<()>`.
    struct FakeOwnedGuard;

    const FN: FiscalNumber = FiscalNumber(42);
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
    /// Written out independently of `send_error_terminalise` — the expectation, not a copy.
    fn expect_send_error() -> RefusalTerminalisePlan {
        RefusalTerminalisePlan { request: REQ, event: "INLINE_SEND_ERROR", code: "SEND_INTERNAL" }
    }

    /// What the store answers for one plan kind. `Live` is the happy-path outcome.
    #[derive(Clone, Copy, PartialEq, Eq, Debug)]
    enum Script {
        Live,
        Empty(EmptyCommitKind),
        Conflict,
        Held,
        Breach,
        Fail,
    }
    /// How the receipt lies about what was authorized.
    #[derive(Clone, Copy, PartialEq, Eq, Debug)]
    enum Tamper {
        None,
        Document,
        Hash,
        Binding,
    }

    /// A SCRIPTABLE store (rev 14). Rev 13's fake always committed the send intent and always
    /// answered `Applied`, so no test could reach a pre-marker refusal, a P8 conflict or a
    /// breach — which is why 26 of 44 matrix cells could be deleted with every test green.
    struct FakeStore {
        send_intent: Script,
        record: Script,
        terminalise: Script,
        abort: Script,
        tamper: Tamper,
        log: Mutex<Vec<(Phase, PlanKind)>>,
        terminalise_plans: Mutex<Vec<(Phase, RefusalTerminalisePlan)>>,
        cas_tuples: AtomicUsize,
    }
    impl Default for FakeStore {
        fn default() -> Self {
            Self {
                send_intent: Script::Live,
                record: Script::Live,
                terminalise: Script::Live,
                abort: Script::Live,
                tamper: Tamper::None,
                log: Mutex::new(Vec::new()),
                terminalise_plans: Mutex::new(Vec::new()),
                cas_tuples: AtomicUsize::new(0),
            }
        }
    }
    impl FakeStore {
        fn writes(&self) -> Vec<(Phase, PlanKind)> {
            self.log.lock().unwrap().clone()
        }
        fn terminalises(&self) -> Vec<(Phase, RefusalTerminalisePlan)> {
            self.terminalise_plans.lock().unwrap().clone()
        }
        fn cas(&self) -> usize {
            self.cas_tuples.load(Ordering::SeqCst)
        }
    }
    fn scripted(script: Script, live: ApplyOutcome) -> Result<ApplyOutcome, StoreError> {
        match script {
            Script::Live => Ok(live),
            Script::Empty(k) => Ok(ApplyOutcome::EmptyCommit(k)),
            Script::Conflict => Ok(ApplyOutcome::Conflict("scripted")),
            Script::Held => Ok(ApplyOutcome::Held(HeldFacts { reservation_id: ReservationId([1; 16]) })),
            Script::Breach => Ok(ApplyOutcome::InvariantBreach(BreachFacts("scripted"))),
            Script::Fail => Err(StoreError("scripted store failure".into())),
        }
    }
    fn applied() -> ApplyOutcome {
        ApplyOutcome::Applied(AppliedFacts { server_fiscal_no: None })
    }
    impl StorePort for FakeStore {
        async fn load_view(&self, _fn_id: FiscalNumber) -> Result<LegacyFnStateView, StoreError> {
            Ok(LegacyFnStateView::default())
        }
        // The fake does NOT police legality (rev 13's did, with its own copy of `resolve`):
        // refusing an illegal triple is the EXECUTOR's job and is what the tests below check.
        async fn apply(
            &self,
            phase: Phase,
            plan: TransitionPlanV1,
        ) -> Result<ApplyOutcome, StoreError> {
            self.log.lock().unwrap().push((phase, plan.kind()));
            match plan {
                TransitionPlanV1::SendIntent(f) => {
                    let mut receipt = SendIntentReceipt {
                        reservation_id: ReservationId([1; 16]),
                        document_id: f.document,
                        request_id: f.request,
                        attempt_no: 1,
                        authorized_generation: 7,
                        envelope_hash: f.envelope_hash,
                        binding: f.binding,
                    };
                    match self.tamper {
                        Tamper::None => {}
                        Tamper::Document => receipt.document_id = DocumentId([0xEE; 16]),
                        Tamper::Hash => receipt.envelope_hash = EnvelopeHash([0xEE; 32]),
                        Tamper::Binding => receipt.binding.contract_version += 1,
                    }
                    scripted(self.send_intent, ApplyOutcome::SendIntentCommitted(receipt))
                }
                TransitionPlanV1::Record(p) => {
                    if self.record == Script::Live {
                        // The adapter's obligation: CONSUME the sealed authority for the CAS.
                        let tuple = p.authority.into_cas_tuple();
                        assert_eq!(tuple.binding, BINDING, "binding must reach the CAS");
                        assert_eq!(tuple.document_id, DOC);
                        self.cas_tuples.fetch_add(1, Ordering::SeqCst);
                    }
                    scripted(
                        self.record,
                        ApplyOutcome::Applied(AppliedFacts { server_fiscal_no: Some("510".into()) }),
                    )
                }
                TransitionPlanV1::RefusalTerminalise(p) => {
                    self.terminalise_plans.lock().unwrap().push((phase, p));
                    scripted(self.terminalise, applied())
                }
                TransitionPlanV1::SignDefectAbort { .. } => scripted(self.abort, applied()),
            }
        }
    }

    struct FakeDps {
        ok: bool,
        calls: AtomicUsize,
    }
    impl FakeDps {
        fn wire_calls(&self) -> usize {
            self.calls.load(Ordering::SeqCst)
        }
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

    type Exec = CompatibilityExecutor<FakeStore, FakeDps>;
    fn exec(store: FakeStore, wire_ok: bool) -> Exec {
        CompatibilityExecutor { store, dps: FakeDps { ok: wire_ok, calls: AtomicUsize::new(0) } }
    }
    fn send_with(ex: &Exec, envelope: BoundSignedEnvelope) -> Result<CommandStep, EngineRefusal> {
        let guard = FakeOwnedGuard;
        let token = AdapterLeaseToken::minted_by_adapter(&guard, FN);
        block_on(ex.run_send_lane(FnLeaseProof::of(&token), FN, facts(), envelope))
    }
    fn send(ex: &Exec) -> Result<CommandStep, EngineRefusal> {
        send_with(ex, envelope())
    }
    fn abort(ex: &Exec) -> Result<CommandStep, EngineRefusal> {
        let guard = FakeOwnedGuard;
        let token = AdapterLeaseToken::minted_by_adapter(&guard, FN);
        block_on(ex.run_sign_defect_abort_lane(FnLeaseProof::of(&token), FN, REQ, DOC))
    }

    // ── the send lane ───────────────────────────────────────────────────────────────

    #[test]
    fn happy_path_consumes_the_capability_and_the_cas_tuple() {
        let ex = exec(FakeStore::default(), true);
        let out = send(&ex).unwrap();
        assert!(matches!(out.outcome, ApplyOutcome::Applied(_)));
        assert_eq!(out.continuation, Continuation::Advance, "P8 Applied ⇒ Advance");
        assert_eq!(ex.dps.wire_calls(), 1, "exactly one wire call");
        assert_eq!(ex.store.cas(), 1, "the sealed authority was consumed once");
        assert_eq!(
            ex.store.writes(),
            vec![(Phase::P6PreCommit, PlanKind::SendIntent), (Phase::P8Record, PlanKind::Record)],
            "tx D, then tx E — and no terminalise on the happy path"
        );
    }

    #[test]
    fn p7r_wire_refusal_owes_exactly_the_inbox_terminalise() {
        let ex = exec(FakeStore::default(), false);
        let out = send(&ex).unwrap();
        assert!(matches!(out.outcome, ApplyOutcome::Applied(_)));
        assert_eq!(out.continuation, Continuation::TerminalRefusal);
        assert_eq!(
            ex.store.writes(),
            vec![
                (Phase::P6PreCommit, PlanKind::SendIntent),
                (Phase::P7RWireRefused, PlanKind::RefusalTerminalise),
            ],
            "tx D + the mandatory terminalise, in the P7-R phase"
        );
        assert_eq!(ex.store.terminalises(), vec![(Phase::P7RWireRefused, expect_send_error())]);
        assert_eq!(ex.store.cas(), 0, "no Record may happen after a refused wire");
    }

    /// The coherence gate, all five comparisons: three ways the RECEIPT can lie and two ways
    /// the ENVELOPE can be a different one. Each: zero wire calls, and — because the marker is
    /// durable — exactly one terminalise.
    #[test]
    fn incoherent_authorization_refuses_before_any_wire_call() {
        let other_hash = EnvelopeHash([0x55; 32]);
        let mut other_binding = BINDING;
        other_binding.protocol_id = 2;
        let cases: Vec<(&str, Tamper, BoundSignedEnvelope)> = vec![
            ("receipt names another document", Tamper::Document, envelope()),
            ("receipt carries another hash", Tamper::Hash, envelope()),
            ("receipt carries another binding", Tamper::Binding, envelope()),
            (
                "envelope hash is not the authorized one",
                Tamper::None,
                BoundSignedEnvelope { bytes: vec![], binding: BINDING, hash: other_hash },
            ),
            (
                "envelope binding is not the authorized one",
                Tamper::None,
                BoundSignedEnvelope { bytes: vec![], binding: other_binding, hash: HASH },
            ),
        ];
        for (label, tamper, env) in cases {
            let ex = exec(FakeStore { tamper, ..Default::default() }, true);
            let out = send_with(&ex, env)
                .unwrap_or_else(|e| panic!("{label}: a post-marker REFUSAL, not an error ({e:?})"));
            assert_eq!(ex.dps.wire_calls(), 0, "{label}: ZERO wire calls");
            assert_eq!(
                ex.store.terminalises(),
                vec![(Phase::P7RWireRefused, expect_send_error())],
                "{label}: the marker is durable, so the terminalise is OWED"
            );
            assert_eq!(ex.store.writes().len(), 2, "{label}: tx D + the terminalise");
            assert_eq!(ex.store.cas(), 0, "{label}");
            assert_eq!(out.continuation, Continuation::TerminalRefusal, "{label}");
        }
    }

    #[test]
    fn wrong_fn_lease_is_a_typed_refusal_with_zero_writes_in_both_lanes() {
        let guard = FakeOwnedGuard;
        let token = AdapterLeaseToken::minted_by_adapter(&guard, FiscalNumber(7)); // FN-B…
        let want = EngineRefusal::LeaseMismatch { held: FiscalNumber(7), wanted: FN };

        let ex = exec(FakeStore::default(), true);
        let err = block_on(ex.run_send_lane(FnLeaseProof::of(&token), FN, facts(), envelope()))
            .unwrap_err(); // …for FN-A
        assert_eq!(err, want);
        assert!(ex.store.writes().is_empty(), "zero store writes");
        assert_eq!(ex.dps.wire_calls(), 0, "zero wire calls");

        let ex = exec(FakeStore::default(), true);
        let err = block_on(ex.run_sign_defect_abort_lane(FnLeaseProof::of(&token), FN, REQ, DOC))
            .unwrap_err();
        assert_eq!(err, want);
        assert!(ex.store.writes().is_empty(), "the abort lane checks the lease too");
    }

    /// The three pre-marker kinds that ARE refusals: an empty tx D, then the mandatory
    /// terminalise with the live event (`inline.rs:913`). No marker ⇒ no wire.
    #[test]
    fn pre_marker_refusal_runs_the_mandatory_terminalise() {
        for kind in [
            EmptyCommitKind::SendOfflineDocRoutedOnline,
            EmptyCommitKind::SendSignedArtifactMissing,
            EmptyCommitKind::SendEnvelopeBuildFailed,
        ] {
            let ex = exec(FakeStore { send_intent: Script::Empty(kind), ..Default::default() }, true);
            let out = send(&ex).unwrap();
            assert_eq!(out.continuation, Continuation::TerminalRefusal, "{}", kind.name());
            assert_eq!(ex.dps.wire_calls(), 0, "{}: no marker, no wire", kind.name());
            assert_eq!(
                ex.store.terminalises(),
                vec![(Phase::Refusal, expect_send_error())],
                "{}",
                kind.name()
            );
            assert_eq!(ex.store.writes().len(), 2, "{}: tx D (empty) + terminalise", kind.name());
        }
    }

    /// Audit round 12, B1. `SendStateConflict` / `SendDocumentMissing` are NOT refusals: the
    /// live path resolves the truth from the ledger and may answer success-shaped. The lane
    /// writes NOTHING more and hands the caller `ResolveReplay`. (Rev 13 terminalised here,
    /// which would have marked an in-flight receipt's inbox `REJECTED`.)
    #[test]
    fn pre_marker_replay_kinds_are_not_refusals() {
        for kind in [EmptyCommitKind::SendStateConflict, EmptyCommitKind::SendDocumentMissing] {
            let ex = exec(FakeStore { send_intent: Script::Empty(kind), ..Default::default() }, true);
            let out = send(&ex).unwrap();
            assert_eq!(out.continuation, Continuation::ResolveReplay, "{}", kind.name());
            assert!(
                matches!(out.outcome, ApplyOutcome::EmptyCommit(k) if k == kind),
                "{}: the lane returns the stage outcome itself",
                kind.name()
            );
            assert_eq!(ex.store.writes(), vec![(Phase::P6PreCommit, PlanKind::SendIntent)]);
            assert!(ex.store.terminalises().is_empty(), "{}: never a false REJECTED", kind.name());
            assert_eq!(ex.dps.wire_calls(), 0);
        }
    }

    /// `(P8, Record, Conflict)`: the authority CAS missed AFTER the wire fired. The lane runs
    /// the owed terminalise itself — it does not hand `ThenRefusalTerminalise` back as a to-do.
    #[test]
    fn p8_authority_mismatch_terminalises_in_lane() {
        let ex = exec(FakeStore { record: Script::Conflict, ..Default::default() }, true);
        let out = send(&ex).unwrap();
        assert_eq!(out.continuation, Continuation::TerminalRefusal);
        assert_eq!(ex.dps.wire_calls(), 1, "the wire DID fire");
        assert_eq!(
            ex.store.writes(),
            vec![
                (Phase::P6PreCommit, PlanKind::SendIntent),
                (Phase::P8Record, PlanKind::Record),
                (Phase::Refusal, PlanKind::RefusalTerminalise),
            ]
        );
        assert_eq!(ex.store.terminalises(), vec![(Phase::Refusal, expect_send_error())]);
    }

    /// A breach is REFUSED at every apply of both lanes, and nothing is written after it.
    #[test]
    fn a_breach_stops_the_lane_at_every_apply() {
        // tx D
        let ex = exec(FakeStore { send_intent: Script::Breach, ..Default::default() }, true);
        assert_eq!(
            send(&ex).unwrap_err(),
            EngineRefusal::Breach { phase: Phase::P6PreCommit, plan: PlanKind::SendIntent }
        );
        assert_eq!(ex.store.writes().len(), 1);
        assert_eq!(ex.dps.wire_calls(), 0);
        // tx E
        let ex = exec(FakeStore { record: Script::Breach, ..Default::default() }, true);
        assert_eq!(
            send(&ex).unwrap_err(),
            EngineRefusal::Breach { phase: Phase::P8Record, plan: PlanKind::Record }
        );
        assert_eq!(ex.store.writes().len(), 2, "no terminalise after a breach");
        // the P7-R terminalise
        let ex = exec(FakeStore { terminalise: Script::Breach, ..Default::default() }, false);
        assert_eq!(
            send(&ex).unwrap_err(),
            EngineRefusal::Breach { phase: Phase::P7RWireRefused, plan: PlanKind::RefusalTerminalise }
        );
        // the abort commit
        let ex = exec(FakeStore { abort: Script::Breach, ..Default::default() }, true);
        assert_eq!(
            abort(&ex).unwrap_err(),
            EngineRefusal::Breach { phase: Phase::P3Abort, plan: PlanKind::SignDefectAbort }
        );
        assert!(ex.store.terminalises().is_empty(), "a breach is not a best-effort failure");
    }

    /// An outcome the matrix does not map for this triple is refused — never advanced past.
    #[test]
    fn an_unmapped_triple_is_refused_not_advanced() {
        let unmapped = |phase, plan, outcome| EngineRefusal::Unmapped { phase, plan, outcome };
        // CS-4 has NO recompute: a pre-marker `Conflict` has no producer and no row.
        for (script, kind) in [
            (Script::Conflict, OutcomeKind::Conflict),
            (Script::Held, OutcomeKind::Held),
            (Script::Empty(EmptyCommitKind::AcquireNoop), OutcomeKind::EmptyCommit(EmptyCommitKind::AcquireNoop)),
        ] {
            let ex = exec(FakeStore { send_intent: script, ..Default::default() }, true);
            assert_eq!(
                send(&ex).unwrap_err(),
                unmapped(Phase::P6PreCommit, PlanKind::SendIntent, kind)
            );
            assert_eq!(ex.dps.wire_calls(), 0, "no capability, no wire");
            assert_eq!(ex.store.writes().len(), 1);
        }
        let ex = exec(FakeStore { record: Script::Held, ..Default::default() }, true);
        assert_eq!(
            send(&ex).unwrap_err(),
            unmapped(Phase::P8Record, PlanKind::Record, OutcomeKind::Held)
        );
        let ex = exec(FakeStore { terminalise: Script::Conflict, ..Default::default() }, false);
        assert_eq!(
            send(&ex).unwrap_err(),
            unmapped(Phase::P7RWireRefused, PlanKind::RefusalTerminalise, OutcomeKind::Conflict)
        );
        let foreign = EmptyCommitKind::SendStateConflict;
        let ex = exec(FakeStore { abort: Script::Empty(foreign), ..Default::default() }, true);
        assert_eq!(
            abort(&ex).unwrap_err(),
            unmapped(Phase::P3Abort, PlanKind::SignDefectAbort, OutcomeKind::EmptyCommit(foreign))
        );
        assert!(ex.store.terminalises().is_empty());
    }

    /// §5.1.1a in the send lane: a failed stage commit still owes the inbox terminalise
    /// (`inline.rs:909-915`); a failed TERMINALISE has nothing after it and propagates.
    #[test]
    fn a_store_failure_follows_its_disposition() {
        // tx D fails ⇒ terminalise, no wire.
        let ex = exec(FakeStore { send_intent: Script::Fail, ..Default::default() }, true);
        let out = send(&ex).unwrap();
        assert_eq!(out.continuation, Continuation::TerminalRefusal);
        assert_eq!(ex.dps.wire_calls(), 0);
        assert_eq!(ex.store.terminalises(), vec![(Phase::Refusal, expect_send_error())]);
        // tx E fails AFTER the wire ⇒ terminalise.
        let ex = exec(FakeStore { record: Script::Fail, ..Default::default() }, true);
        let out = send(&ex).unwrap();
        assert_eq!(out.continuation, Continuation::TerminalRefusal);
        assert_eq!(ex.dps.wire_calls(), 1);
        assert_eq!(ex.store.terminalises(), vec![(Phase::Refusal, expect_send_error())]);
        assert_eq!(ex.store.writes().len(), 3);
        // the terminalise itself fails ⇒ propagates.
        for (store, wire_ok) in [
            (FakeStore { terminalise: Script::Fail, ..Default::default() }, false),
            (FakeStore { send_intent: Script::Fail, terminalise: Script::Fail, ..Default::default() }, true),
        ] {
            let ex = exec(store, wire_ok);
            assert_eq!(
                send(&ex).unwrap_err(),
                EngineRefusal::Store("scripted store failure".into())
            );
        }
    }

    // ── the q5u abort lane ──────────────────────────────────────────────────────────

    /// The best-effort abort: whatever it does — commits, commits empty, or FAILS — the
    /// mandatory terminalise runs, with the live event and code (`inline.rs:861-867`).
    #[test]
    fn best_effort_abort_always_reaches_the_mandatory_terminalise() {
        let want = RefusalTerminalisePlan { request: REQ, event: "INLINE_SIGN_FAIL", code: "SIGN_INTERNAL" };
        for script in [
            Script::Live,
            Script::Empty(EmptyCommitKind::SignAbortTransitionNoop),
            Script::Fail,
        ] {
            let ex = exec(FakeStore { abort: script, ..Default::default() }, true);
            let out = abort(&ex)
                .unwrap_or_else(|e| panic!("{script:?}: the abort is best-effort ({e:?})"));
            assert_eq!(out.continuation, Continuation::TerminalRefusal, "{script:?}");
            assert_eq!(ex.store.terminalises(), vec![(Phase::Refusal, want.clone())], "{script:?}");
            assert_eq!(
                ex.store.writes(),
                vec![
                    (Phase::P3Abort, PlanKind::SignDefectAbort),
                    (Phase::Refusal, PlanKind::RefusalTerminalise),
                ],
                "{script:?}"
            );
        }
        // …and when the TERMINALISE fails there is nothing left to do: it propagates.
        let ex = exec(FakeStore { terminalise: Script::Fail, ..Default::default() }, true);
        assert_eq!(abort(&ex).unwrap_err(), EngineRefusal::Store("scripted store failure".into()));
    }

    // ── the matrix and the disposition table: double entry ──────────────────────────

    type Cell = (Phase, PlanKind, OutcomeKind, Continuation);

    /// §5.1.3, written a SECOND time, row by row from the spec table. `matrix()` must equal it
    /// cell for cell. This is double-entry bookkeeping, not behaviour: it makes every change to
    /// the matrix a deliberate two-place edit and proves nothing else is mapped.
    fn spec_table() -> Vec<Cell> {
        use Continuation as C;
        use EmptyCommitKind as E;
        use OutcomeKind as O;
        use Phase as F;
        use PlanKind as P;
        let empty = O::EmptyCommit;
        let mut t: Vec<Cell> = vec![
            // P0/P1 and P1′
            (F::P1Acquire, P::AcquireProceed, O::Applied, C::Advance),
            (F::P1Acquire, P::AcquireProceed, empty(E::AcquireNoop), C::ResolveAgainstLedger),
            (F::P1Acquire, P::AcquireResume, O::Applied, C::Advance),
            (F::P1Acquire, P::AcquireResume, empty(E::AcquireNoop), C::ResolveAgainstLedger),
            (F::P1Acquire, P::AcquireReject, O::Applied, C::TerminalRefusal),
            (F::P1Snapshot, P::AcquireSnapshotReloadReject, O::Applied, C::TerminalRefusal),
            (
                F::P1Snapshot,
                P::AcquireSnapshotReloadReject,
                empty(E::AcquireSnapshotRejectLoserNoop),
                C::ResolveAgainstLedger,
            ),
            // F-begin
            (F::FBegin, P::InboxSyntheticBeginInsert, O::Applied, C::Advance),
            (F::FBegin, P::InboxSyntheticBeginInsert, O::Conflict, C::TerminalRefusal),
            // P4 / P3-abort / P5
            (F::P4SignPersist, P::SignPersist, O::Applied, C::Advance),
            (
                F::P4SignPersist,
                P::SignPersist,
                empty(E::SignPersistCasNotApplied),
                C::ThenRefusalTerminalise,
            ),
            (F::P3Abort, P::SignDefectAbort, O::Applied, C::ThenRefusalTerminalise),
            (
                F::P3Abort,
                P::SignDefectAbort,
                empty(E::SignAbortTransitionNoop),
                C::ThenRefusalTerminalise,
            ),
            (F::P5OfflineAck, P::OfflineAckCommit, O::Applied, C::TerminalSuccess),
            (F::P5OfflineAck, P::OfflineAckUnstampedAbort, O::Applied, C::ThenRefusalTerminalise),
            (F::P5OfflineAck, P::OfflineAckRefused, O::Applied, C::ThenRefusalTerminalise),
            // P6 pre-commit
            (F::P6PreCommit, P::SendIntent, O::SendIntentCommitted, C::Advance),
            (F::P6PreCommit, P::SendIntent, empty(E::SendStateConflict), C::ResolveReplay),
            (F::P6PreCommit, P::SendIntent, empty(E::SendDocumentMissing), C::ResolveReplay),
            (
                F::P6PreCommit,
                P::SendIntent,
                empty(E::SendOfflineDocRoutedOnline),
                C::ThenRefusalTerminalise,
            ),
            (
                F::P6PreCommit,
                P::SendIntent,
                empty(E::SendSignedArtifactMissing),
                C::ThenRefusalTerminalise,
            ),
            (
                F::P6PreCommit,
                P::SendIntent,
                empty(E::SendEnvelopeBuildFailed),
                C::ThenRefusalTerminalise,
            ),
            (F::P6PreCommit, P::SendIntentSignerRefusedAudit, O::Applied, C::ThenRefusalTerminalise),
            // P7-R / P8
            (F::P7RWireRefused, P::RefusalTerminalise, O::Applied, C::TerminalRefusal),
            (F::P8Record, P::Record, O::Applied, C::Advance),
            (F::P8Record, P::Record, O::Conflict, C::ThenRefusalTerminalise),
            // P9 — a stale-generation no-op continues exactly like `Applied`
            (F::P9Apply, P::ApplyAcceptedOnlineIssuance, O::Applied, C::Advance),
            (F::P9Apply, P::ApplyAcceptedOnlineIssuance, empty(E::ApplyStaleGeneration), C::Advance),
            (F::P9Apply, P::ApplyRejectedPreSent, O::Applied, C::ThenRefusalTerminalise),
            (
                F::P9Apply,
                P::ApplyRejectedPreSent,
                empty(E::ApplyStaleGeneration),
                C::ThenRefusalTerminalise,
            ),
            (F::P9Apply, P::ApplyErrorRetryable, O::Applied, C::AnswerInProgress),
            (F::P9Apply, P::ApplyErrorRetryable, empty(E::ApplyStaleGeneration), C::AnswerInProgress),
            (F::P9Apply, P::ApplyHeldTransient, O::Held, C::AnswerInProgress),
            (F::P9Apply, P::ApplyHeldTransient, empty(E::ApplyStaleGeneration), C::AnswerInProgress),
            // P10b / P10c / PZ-1a
            (F::P10bKvt, P::KvtAdvanceFromSent, O::Applied, C::Advance),
            (F::P10cFinalize, P::FinalizeAck, O::Applied, C::TerminalSuccess),
            (F::P10cFinalize, P::FinalizeAck, empty(E::FinalizeAlreadyAcked), C::TerminalSuccess),
            (F::P10cFinalize, P::FinalizeAck, empty(E::FinalizeStateConflict), C::StructuralDrift),
            (F::P10cFinalize, P::FinalizeAck, empty(E::FinalizeDocumentMissing), C::StructuralDrift),
            (F::PZ1aQuiescenceFinalize, P::FinalizeAck, O::Applied, C::Advance),
            (
                F::PZ1aQuiescenceFinalize,
                P::FinalizeAck,
                empty(E::FinalizeAlreadyAcked),
                C::SwallowedRetryRead,
            ),
            (
                F::PZ1aQuiescenceFinalize,
                P::FinalizeAck,
                empty(E::FinalizeStateConflict),
                C::SwallowedRetryRead,
            ),
            (
                F::PZ1aQuiescenceFinalize,
                P::FinalizeAck,
                empty(E::FinalizeDocumentMissing),
                C::SwallowedRetryRead,
            ),
            // refusal / escalation / audit
            (F::Refusal, P::PreAcquireTerminalise, O::Applied, C::TerminalRefusal),
            (F::Refusal, P::PreAcquireTerminalise, empty(E::PreAcquireNotNew), C::ResolveAgainstLedger),
            (F::Refusal, P::RefusalTerminalise, O::Applied, C::TerminalRefusal),
            (F::Escalation, P::EscalateShiftToManualRecon, O::Applied, C::ThenRefusalTerminalise),
            (F::AnyAudit, P::Audit, O::Applied, C::Advance),
        ];
        // P2 — both pin plans, the same seven outcomes.
        for plan in [P::SignPinFresh, P::SignPinReentry] {
            t.push((F::P2SignPin, plan, O::Applied, C::Advance));
            for kind in [
                E::SignPinRowMissing,
                E::SignPinStateConflict,
                E::SignPinD5GateBlocked,
                E::SignPinSnapshotIdMismatch,
                E::SignPinNodeStateMissing,
                E::SignPinLost,
            ] {
                t.push((F::P2SignPin, plan, empty(kind), C::ThenRefusalTerminalise));
            }
        }
        t
    }

    /// Every one of the 17 × 25 × 25 triples: mapped exactly as the table says, or not at all.
    #[test]
    fn matrix_is_exactly_the_spec_table() {
        let table = spec_table();
        assert_eq!(table.len(), 62, "the spec table has 62 cells");
        for (i, a) in table.iter().enumerate() {
            for b in &table[i + 1..] {
                assert!(
                    (a.0, a.1, a.2) != (b.0, b.1, b.2),
                    "duplicate key in the table: {:?}",
                    (a.0, a.1, a.2)
                );
            }
        }
        let outcomes = OutcomeKind::all();
        assert_eq!(outcomes.len(), 5 + EmptyCommitKind::ALL.len());
        let mut checked = 0usize;
        for &phase in Phase::ALL {
            for &plan in PlanKind::ALL {
                for &outcome in &outcomes {
                    let want = table
                        .iter()
                        .find(|c| c.0 == phase && c.1 == plan && c.2 == outcome)
                        .map(|c| c.3);
                    assert_eq!(
                        matrix(phase, plan, outcome),
                        want,
                        "({}, {}, {outcome:?})",
                        phase.name(),
                        plan.name()
                    );
                    checked += 1;
                }
            }
        }
        assert_eq!(checked, 17 * 25 * 25);
    }

    /// No orphans: every plan, phase, empty-commit kind and continuation is used by some cell,
    /// every outcome tag except the breach is, and the breach never is. The lists are the
    /// generated `ALL` constants, so a variant cannot be forgotten here.
    #[test]
    fn every_closed_variant_is_used_by_the_matrix() {
        let table = spec_table();
        assert_eq!((PlanKind::ALL.len(), Phase::ALL.len(), EmptyCommitKind::ALL.len()), (25, 17, 20));
        for &p in PlanKind::ALL {
            assert!(table.iter().any(|c| c.1 == p), "plan {} is mapped nowhere", p.name());
        }
        for &f in Phase::ALL {
            assert!(table.iter().any(|c| c.0 == f), "phase {} has no row", f.name());
        }
        for &k in EmptyCommitKind::ALL {
            assert!(
                table.iter().any(|c| c.2 == OutcomeKind::EmptyCommit(k)),
                "empty-commit kind {} has no row",
                k.name()
            );
        }
        for &c in Continuation::ALL {
            assert!(table.iter().any(|cell| cell.3 == c), "continuation {} is dead", c.name());
        }
        for &t in OutcomeTag::ALL {
            let used = table.iter().any(|c| c.2.tag() == t);
            assert_eq!(used, t != OutcomeTag::InvariantBreach, "outcome tag {}", t.name());
        }
    }

    /// The phase key is load-bearing in BOTH tables.
    #[test]
    fn the_same_plan_differs_by_phase() {
        let drift = OutcomeKind::EmptyCommit(EmptyCommitKind::FinalizeStateConflict);
        assert_ne!(
            matrix(Phase::P10cFinalize, PlanKind::FinalizeAck, drift),
            matrix(Phase::PZ1aQuiescenceFinalize, PlanKind::FinalizeAck, drift)
        );
        assert_ne!(
            store_err_disposition(Phase::P10cFinalize, PlanKind::FinalizeAck),
            store_err_disposition(Phase::PZ1aQuiescenceFinalize, PlanKind::FinalizeAck)
        );
    }

    /// §5.1.1a, written a second time.
    #[test]
    fn store_err_disposition_is_exactly_the_spec_table() {
        use PlanKind as P;
        use StoreErrDisposition as D;
        let by_plan: Vec<(PlanKind, StoreErrDisposition)> = vec![
            (P::AcquireSnapshotReloadReject, D::ThenPreAcquireTerminalise),
            (P::AcquireProceed, D::ThenPreAcquireTerminalise),
            (P::AcquireResume, D::ThenPreAcquireTerminalise),
            (P::AcquireReject, D::ThenPreAcquireTerminalise),
            (P::SignPinFresh, D::ThenRefusalTerminalise),
            (P::SignPinReentry, D::ThenRefusalTerminalise),
            (P::SignPersist, D::ThenRefusalTerminalise),
            (P::SignDefectAbort, D::SwallowAndContinue),
            (P::InboxSyntheticBeginInsert, D::Propagate),
            (P::OfflineAckCommit, D::ThenRefusalTerminalise),
            (P::OfflineAckUnstampedAbort, D::ThenRefusalTerminalise),
            (P::OfflineAckRefused, D::ThenRefusalTerminalise),
            (P::SendIntent, D::ThenRefusalTerminalise),
            (P::SendIntentSignerRefusedAudit, D::ThenRefusalTerminalise),
            (P::Record, D::ThenRefusalTerminalise),
            (P::ApplyAcceptedOnlineIssuance, D::ThenRefusalTerminalise),
            (P::ApplyRejectedPreSent, D::ThenRefusalTerminalise),
            (P::ApplyErrorRetryable, D::ThenRefusalTerminalise),
            (P::ApplyHeldTransient, D::ThenRefusalTerminalise),
            (P::KvtAdvanceFromSent, D::ThenResolveReplay),
            (P::FinalizeAck, D::ThenResolveReplay),
            (P::PreAcquireTerminalise, D::Propagate),
            (P::RefusalTerminalise, D::Propagate),
            (P::EscalateShiftToManualRecon, D::ThenRefusalTerminalise),
            (P::Audit, D::ThenRefusalTerminalise),
        ];
        assert_eq!(by_plan.len(), PlanKind::ALL.len());
        for &phase in Phase::ALL {
            for &plan in PlanKind::ALL {
                let default = by_plan
                    .iter()
                    .find(|(p, _)| *p == plan)
                    .unwrap_or_else(|| panic!("plan {} has no disposition row", plan.name()))
                    .1;
                // The ONE phase-dependent row.
                let want = if (phase, plan) == (Phase::PZ1aQuiescenceFinalize, P::FinalizeAck) {
                    D::ThenPreAcquireTerminalise
                } else {
                    default
                };
                assert_eq!(
                    store_err_disposition(phase, plan),
                    want,
                    "({}, {})",
                    phase.name(),
                    plan.name()
                );
            }
        }
        for &d in StoreErrDisposition::ALL {
            assert!(by_plan.iter().any(|(_, x)| *x == d), "disposition {} is dead", d.name());
        }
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
        let fut = ex.run_sign_defect_abort_lane(FnLeaseProof::of(&token), FiscalNumber(1), REQ, DOC);
        assert_send(&fut);
        drop(fut);
    }
}
