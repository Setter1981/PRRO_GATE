# Spec #6 — The per-FN transition coordinator (CS-4)

Status: **DRAFT rev 14** (the response to audit round 12 —
`2026-12-04-spec6-audit-round-12.md`, 3 blockers / 3 majors — plus the row-by-row re-derivation
of the whole §5.1.3 matrix that round asked for, which found eight more wrong or incomplete
rows; grounding `main = 83fda131`, no change under `rust/prro/src` since `4074ed96`; toolchain
1.95.0). **Not locked** — see §10.

**Process note, recorded deliberately.** Rev 12's skeleton passed 12/12 while, as a five-lens
adversarial sweep demonstrated by execution, 23 of its 41 matrix arms could be deleted with every
test still green, the mandatory terminalise could be removed unnoticed, and the lease "fix" was
the previous round's defect moved one indirection down. The root cause was singular: **nothing
read the matrix's output** — `assert_matrix` asked only `is_some()` and the executor never
branched on `Continuation`. A green artifact is not evidence; an artifact whose canaries fire is.
Owner: architect session. Audit: external, via operator conduit.
Companions: spec #1 (LOCKED rev 3) · spec #2 (LOCKED rev 2) · spec #4B (LOCKED) · plan rev 5
(LOCKED) · roadmap (CS-4 gate).

**Process note for rev 14.** Rev 13 said "delete a mapped arm ⇒ the corresponding directed test
REDs". Audit round 12 measured it: 26 of 44 cells could be deleted, 13 of 21 executor mutations
survived, and the "sealed" values could be fabricated from a sibling module. Two lessons are now
built into the artifact rather than promised. **(1) A claim about teeth is replaced by the
output of a committed script** (`…port-skeleton.measure.py`, §9 R6-17b). **(2) A matrix row is
derived from the CONSUMER of a stage outcome** (`inline.rs` / `inline_map.rs`), never from the
stage: every wrong row of rev 13 had correct citations — they pointed at the stage.

Rev 14 changelog (audit round 12 + consumer re-derivation; the row verdicts are in the round-12
report's addendum):
- **[B1] P6 `SendStateConflict` / `SendDocumentMissing` are not refusals.** They classify as
  `SendDisposition::ResolveReplay` (`inline_map.rs:438-441` → `inline.rs:979-1016`): the ledger
  answers, possibly success-shaped, and unknown truth writes NOTHING. Rev 13 terminalised, which
  would have marked an in-flight receipt's inbox `REJECTED`. New continuation `ResolveReplay`.
- **[B2] `ApplyErrorRetryable` and `ApplyHeldTransient` answer `202 IN_PROGRESS` and write
  nothing** (`inline_map.rs:432` → `inline.rs:955-978`). New continuation `AnswerInProgress`;
  `ThenRefusalTerminalise` stays for `ApplyRejectedPreSent` only.
- **[B3] the normative body now contains its own changelog.** §5.1 has 25 variants
  (`ApplyHeldTransient`, its payload, its A.5 row); §5.1.1 declares all 20 kinds; §5.1.1a is
  rewritten; §6.1 is re-copied from the artifact.
- **[M1] teeth are measured.** A scriptable fake store drives refusal, replay, conflict, breach,
  unmapped and store-failure through both lanes; `matrix()` is compared cell for cell with a
  second copy. Measured: 62/62 cell deletions, 62/62 swaps, 12/12 disposition swaps and 31/31
  executor mutations killed — and §9 R6-17b says how few of the cell kills are behavioural.
- **[M2] the sealed values live in the private `delivery` module**; fabricating any of them from
  a sibling module is E0451.
- **[M3] one conflict story.** `RecomputeOnce`, `PostMarkerResolutionOwned`, `BenignDrop` and
  the phase `P6Committed` are REMOVED — none has a live producer (§5.4). **OQ-5, resolved by
  the operator 2026-12-05: recompute moves to CS-5** (§10). `ApplyOutcome::Conflict` has exactly two producers in CS-4: the F-begin
  duplicate insert and the P8 authority miss.
- **New from the re-derivation** (not in the round-12 report):
  - `EmptyCommit(ApplyStaleGeneration)` is **not terminal**. `stage_send.rs:1992-1993` discards
    the apply result (`Ok(_) => {}`) and returns the record-time decision, so a stale no-op
    continues exactly like `Applied` for the same plan.
  - `StoreErrDisposition` was wrong for three plans and is now keyed on the phase. A KVT or
    finalize failure owes `ResolveReplay`, not a terminalise (`inline.rs:1113-1143` — the `:1124`
    rev 13 cited as "mandatory" is the CONDITIONAL one, and following rev 13 would have marked
    an ISSUED receipt `REJECTED` on a transient database error); an F-begin insert failure
    propagates (`:1700-1702`); acquire failures and a PZ-1a finalize failure owe the
    PRE-ACQUIRE terminalise (`:803-821`, `:1880-1896`).
  - Escalation has no `Conflict` outcome: already-RMR is a pre-read short-circuit that issues no
    plan (`backlog_drain.rs:2467-2470`); a non-`Applied` CAS is an `Err`.
  - `RefusalTerminalisePlan.abort_dangling` is removed: the live sweep is unconditional
    (`inline.rs:408-411`), so the field could only restate behaviour — or, if obeyed, change it.
  - Rows corrected: P1′ loser (the consumer DOES audit it), P4 CAS miss (the doc abort is
    conditional), P5 happy path (the inbox is NOT written in-command), P6 signer-refused (event
    and line). §5.1.3a is added: P10a `online_confirm` had no rows at all.
- **[minor]** citations fixed per the round-12 table (A.1 row 21, `shifts.rs:317`,
  `stage_send.rs:829`, `inline.rs:844`, `ux_fd_fn_zrn`, the rewind arm); R6-15 defined; nine
  `NotNew` sites; 31 `DEFAULT (CURRENT_TIMESTAMP)`; §3.1's three short rows; stale test names;
  R6-17 no longer says CI runs the artifact (nothing does yet).

**The changelogs below (rev 13 … rev 7) are HISTORY, kept unedited.** Where one disagrees with
the rev 14 body, the body wins. In particular these earlier statements are superseded:
`RecomputeOnce` / `PostMarkerResolutionOwned` / `P6Committed` (removed, §5.4), "everything else
⇒ `FailLoud`" and `:1124` as a mandatory terminalise (§5.1.1a), "ten live `NotNew` sites"
(nine), `wrong_fn_lease_is_rejected` (renamed), and every "delete X ⇒ test Y REDs" sentence
(replaced by the measured table in §9 R6-17b).

Rev 13 changelog (self-adversarial pass, 5 lenses + adjudication; every item grounded at
file:line and several demonstrated by running a mutation):
- **#14 root cause — the matrix is now load-bearing.** `resolve(phase, plan, outcome) ->
  Result<Continuation, EngineRefusal>` replaces the `is_some()` gate; lanes return
  `CommandStep { outcome, continuation }` and every directed test asserts the CONTINUATION
  VALUE. Canaries now fire: deleting the mandatory terminalise REDs
  `p7r_refusal_terminalises_inbox_and_the_outcome_is_matrix_legal`; deleting
  `(P8Record, Record, Applied)` REDs too. Both survived in rev 12.
- **#6** the `InvariantBreach` short-circuit is gone — `resolve` REFUSES a breach instead of
  mapping it to `Some(Breach)`, which had left the legality gate permanently open on the one
  outcome it named.
- **#1** the lease borrows the REAL guard: `AdapterLeaseToken<'g, G: ?Sized>` is generic over the
  adapter's guard type, so dropping it and then minting a proof no longer compiles. Rev 12's
  `AdapterGuard` was an engine-side stand-in with a public ctor — the rev-9 defect relocated.
- **#3** both public lanes take the lease; the abort lane had none.
- **#4** `StoreErrDisposition` is three-valued: `ThenMandatoryTerminalise` is the live behaviour
  for the propagating sites (`inline.rs:810/:864/:877/:913/:1124`), where `FailLoud` would have
  left an inbox row resting `PROCESSING` forever.
- **#7** `PreAcquireNotNew` → `ResolveAgainstLedger` (ten live sites; the path can answer 200).
- **#8** `(P8Record, Conflict)` → `ThenRefusalTerminalise` (`AuthorityMismatch` is a documented
  HARD error, not a benign drop).
- **#10** only the ACCEPTED apply advances; reject/ER are followed by escalate + terminalise.
- **#11** six sign-pin refusal kinds added — without them every routine P2 refusal classified as
  `InvariantBreach` ⇒ node STOP.
- **#12** `ApplyHeldTransient` — the dominant live apply family had no plan variant at all.
- **#13** the P7-R test now asserts the second commit and the continuation value.
- **#15** the pre-marker refusal carries the real `RequestId` (copied before `facts` moves).
- **#5/#16** the two `EmptyCommit(*)` cells left in the normative matrix are enumerated, and
  §6.1's signature is re-copied from the artifact (its `InvariantBreach` sentence contradicted
  §5.1.3's post-marker refusal).

Rev 12 changelog (audit round 11) — the auditor reproduced rev 11 (9/9 green) and found the
artifact still green while required behaviour was missing. All four verified against the code:
- **[P0-1] A post-marker coherence refusal now TERMINALISES.** The gate runs after
  `SendIntentCommitted`, i.e. with a durable `CALL_STARTED`, so it is P7-R — yet the flow
  returned early via `?` and skipped the mandatory `apply(RefusalTerminalise)`; the test stayed
  green because it only counted wire calls. Both post-marker paths (wire refused / receipt
  incoherent) now carry the SAME sealed facts through ONE consumption
  (`consume_post_marker_refusal`), and the test asserts **two store writes and exactly one
  terminalise**. `SendIntentReceipt` gains `request_id` — without it the sealed event cannot
  build the plan after `SendIntentFacts` was moved into the store.
- **[P0-2] The `EmptyCommit(_)` wildcards are gone.** They made
  `(PZ1a, FinalizeAck, EmptyCommit(AcquireNoop))` and
  `(P3Abort, SignDefectAbort, EmptyCommit(SendStateConflict))` "legal" — the very class the
  matrix test existed to exclude. Kinds are enumerated per arm, a 14th arm
  `SignAbortTransitionNoop` is added for the live q5u abort no-op (`stage_sign.rs:833-852`), and
  `empty_kind_guard` is exhaustive over the enum.
- **[P0-3] Intake `Noop` and post-marker `Conflict` had wrong continuations.** Verified:
  `inline.rs:825-850` writes the best-effort audit and then `resolve_against_ledger` — neither
  progress nor refusal ⇒ new `ResolveAgainstLedger`. And a post-marker `Conflict` is not a
  breach ⇒ new `PostMarkerResolutionOwned` (retry forbidden; ownership passes to P8/P9, boot or
  the operator).
- **[P0-4] A best-effort store `Err` no longer cancels the mandatory second commit.** A
  `StoreError` is not an `ApplyOutcome`, so the matrix could not express this; §5.1.1a's
  `store_err_disposition` does, and `best_effort_abort_failure_still_terminalises` drives the
  executor with an `Err`-returning fake to prove the terminalise still runs.
- **[hygiene]** the 12-test transcript replaces the stale "three tests"/"6 tests" quotes; the
  port bound is stated as `: Sync` + `Send` futures everywhere; `AppliedFacts` gains
  `BeginMinted`, `AbortedOnDefect` and `OfflineRefusalCommitted`.

Rev 11 changelog (audit round 10) — the auditor reproduced rev 10's skeleton (6/6 green) and
showed the SPEC still disagreed with it in four places. All four verified against the code:
- **[P0-1] One declaration, and §2 now copied FROM the artifact.** The leftover
  "representative" payload block is deleted (its `AcquireProceedPlan` had already drifted from
  §5.1.2's by a `snapshot` field); §2's transcript is the real 9-test run; `StorePort::apply`
  carries the `phase` argument the skeleton always had; and the bound is stated as it is —
  `trait …: Sync` with `+ Send` futures, which is what makes the executor future `Send`.
- **[P0-2] Four stage outcomes are NOT terminal.** Verified: `stage_sign.rs:593-596` returns
  `Err` after an EMPTY commit and `inline.rs:861-866` runs a mandatory second commit that
  **ABORTS** the dangling `PREPARED` doc; `SignDefectAbort`'s first commit is best-effort and the
  sign error proceeds to that same terminalise; `OfflineAckUnstampedAbort` / `OfflineAckRefused`
  are followed by a separate terminalise at `inline.rs:898-904` (my own Appendix A.3 row 11 said
  so). New continuation `ThenRefusalTerminalise` models the second boundary. The `Audit` row's
  blanket "never gates progress" is corrected — `dispatch.rs:226` and `backlog_drain.rs:2493`
  PROPAGATE, and a store `Err` is not an `ApplyOutcome` at all.
- **[P0-3] The lease lifetime is now real.** `AdapterLeaseToken<'g>` **borrows** the adapter's
  guard, so `mint(); drop(guard); run(&token)` no longer type-checks. Rev 10's claim that the
  proof "cannot outlive the guard scope" was false; it is now enforced rather than asserted.
- **[P0-4] Exhaustiveness has a mechanism.** `matrix()` dispatches on all **24** `PlanKind`
  variants with no wildcard; three guard functions are exhaustive over `Phase`, `OutcomeKind`
  and `PlanKind` and are called over every variant by
  `compile_guards_cover_every_variant`; `SendIntent + Conflict` is split into **P6PreCommit**
  (recompute once) and **P6Committed** (never), matching §5.4's corrected table. The honest
  limit — inner `(phase, outcome)` arms end in `_ => None` — is stated in R6-17b instead of
  being glossed. 9 tests, all green.

Rev 10 changelog (audit round 9) — the auditor **reproduced** the rev-9 skeleton and showed it
proved a narrower model than the spec claimed. Every point below was verified against the code
before answering:
- **[P0-1] `&dyn` was still in §6.1** — the exact E0038 form the skeleton existed to retire. The
  delivery module is now generic (`authorize_submission<S: StorePort>`,
  `submit_authorized<D: RawDpsPort>`), identical to the compiled artifact.
- **[P0-2] The matrix is re-keyed on `(phase, plan, outcome)` and corrected against live code.**
  Verified divergences, all fixed: the snapshot-reload LOSER arm returns `Noop`, not a refusal
  (`stage_acquire.rs:191`, winner returns `Rejected{InvalidPayload}`); `stage_sign.rs:556-570`
  has a live empty commit when the CAS is not `Applied` (new `SignPersistCasNotApplied` kind);
  `stage_send.rs:1654`'s gate produces `PreOutcome::OfflineDocRoutedOnline` — so the invented
  `SendGoOnlineModeRace` kind is DELETED as a duplicate; `AcquireNoop` does write the
  best-effort `INLINE_NOOP_UNEXPECTED` audit and then resolves against the ledger, so its row
  no longer claims "inbox untouched"; the missing plans (`InboxSyntheticBeginInsert`, three
  `OfflineAck*`, `SendIntentSignerRefusedAudit`) are added; `FinalizeAck + StateConflict` is
  proof that the key needs the phase — structural drift at P10c, swallowed re-read inside the
  Z-quiescence pass; and `SendIntent + Conflict` is split into **pre-commit** (recompute once)
  vs **after `SendIntentCommitted`** (post-CALL_STARTED, no retry ever).
- **[P0-3] The green-on-wrong-semantics test is fixed, and the artifact now proves the flow.**
  The old P7-R test accepted `EmptyCommit(AcquireNoop)` for a `RefusalTerminalise` — a pair this
  spec calls `InvariantBreach` — because it asserted only the constructor. The skeleton now:
  builds `AuthorizedSubmission`; enforces receipt↔facts↔envelope coherence BEFORE the wire
  (**zero wire calls** on mismatch, asserted by a counting fake); carries the protocol binding
  in `RecordCasTuple`; actually calls `into_cas_tuple()`; and checks **every** `(phase, plan,
  outcome)` against the matrix, so a spec-illegal pair cannot pass. 6 tests, all green.
- **[P0-4] The lease claim is downgraded to what Rust can express.** `AdapterLeaseToken` is
  minted by the adapter while it holds the real guard; `FnLeaseProof<'a>` **borrows** it (so the
  proof cannot outlive the guard scope) and carries the FN brand. The spec now states plainly
  that cross-crate unforgeability is **not expressible** — enforcement is the adapter + R6-16's
  scan, not a type-system claim. Wrong-FN is a **typed `EngineRefusal::LeaseMismatch` with zero
  writes**, not a panic.
- **[fixes]** duplicate payload block removed (one normative declaration, §5.1.2);
  `AppliedFacts`/`HeldFacts`/`WhichPrecondition`/`BreachFacts` defined; `EmptyCommitKind` is 13
  arms and the changelog agrees; the skeleton's ownership note records that `FiscalNumber` and
  `ReservationId` do **not** yet live in `prro-domain` (CS-4a promotes them; `DocumentId` /
  `RequestId` already do); the ports are `: Sync` with `+ Send` futures (the pair that makes the
  executor future `Send`, asserted at compile time); the status line names the right round.

Rev 9 changelog (audit round 8) — the auditor **compiled** the rev-8 port block and it did not build;
that is now fixed with evidence rather than prose:
- **[P0-1] Ports are GENERIC, not `dyn` (E0038 confirmed).** `async fn` in a trait makes it
  dyn-incompatible on 1.95, and `prro-engine` may not add `async-trait` (deps = `prro-domain`
  only). Normative choice: **AFIT + `impl Future + Send`, consumed through a generic executor**
  — zero deps, zero boxing, fakes work naturally. **Proof artifact:
  `docs/superpowers/specs/2026-08-27-spec6-port-skeleton.rs`** — compiles and passes 3 tests
  under `rustc --edition 2021 --test <file>` on 1.95.0 (`#![forbid(unsafe_code)]`, no tokio, no
  external crates). §2's block is now that file, verbatim.
  (CS-6 note: runtime DPS-protocol selection is served by **enum dispatch inside the adapter**,
  not by a `dyn` port — the port stays generic.)
- **[P0-2] ONE declaration.** §2 no longer redeclares `ApplyOutcome` (it points at §5.1); §5.1 is
  the sole declaration and now defines **every** payload type; **A.5 is converted from a second
  enum into a site→variant MAPPING TABLE**, with its stale names (`SendIntentAuthorize`,
  `RecordOutcome`) and its shell/unreachable rows corrected in place.
- **[P0-3] `EmptyCommit` carries its branch.** A unit variant erased the public outcome, so it is
  now `EmptyCommit(EmptyCommitKind)` over a closed 11-arm enum, plus a normative
  **(plan × outcome) → event / next phase** matrix (§5.5) and an exhaustiveness pin.
- **[P0-4] The capability flow matches the corrected P7-R.** `SubmitRefusedEvent` consumes the
  sealed `UnobservedStartedFacts` and exposes exactly ONE constructor — `into_inbox_terminalise()`
  — so the inbox terminalise is expressible and reservation/node mutation is **not**. The store
  adapter obtains the CAS tuple via the CONSUMING `AttemptObservationFacts::into_cas_tuple()`.
  Both are in the compiled skeleton (test `p7r_refusal_terminalises_inbox_only`).
- **[P1-5] The lease is branded.** The engine never names a tokio type: it takes
  `FnLeaseProof<'a>` — adapter-constructed, carrying the `FiscalNumber` it was taken for — so a
  wrong-FN lease is caught. Skeleton test `wrong_fn_lease_is_rejected` demonstrates it.
- **[P1-6] Auto-Z quiescence resolved one way:** the straggler finalizes go through
  `StorePort::apply(FinalizeAck)` **even when the shell drives them**, so R6-6/R6-14 keep
  covering every doc-state mutation; only the `AUTO_Z_QUIESCENCE_PENDING` audit stays a direct
  shell write.
- **[hardening] Fault symmetry is executable:** a test-only injector keyed by
  `(AuditSite, ordinal)` (and a SQLite failure trigger for the store half) drives the SAME
  schedule into both twins, which is what makes A.4's "compare, don't wildcard" rule checkable.

Rev 8 changelog (audit round 7) — **including one error of mine the auditor caught, stated plainly**:
- **The coordinator BOUNDARY is now a first-class decision (§2.5, blocker 1).** Rev 7 let Appendix A
  pull handler- and auto-Z-level writes into `TransitionPlanV1` while §8 promised the coordinator is
  the sole caller of `inline::run` — and auto-Z **already holds the FN lease** (`app.rs:915`), so an
  executor that acquired the lease itself would **deadlock** (the gate is a non-reentrant
  `tokio::sync::Mutex`). Resolution: the coordinator's scope starts at an existing
  `InboxRow → FiscalizeIntake` and it **receives the lease as proof, never acquires it** — exactly
  today's `inline::run(_fn_gate: &OwnedMutexGuard)` shape. Handler intake/release and the auto-Z
  prelude are **shell effects**, explicitly NOT plans (Appendix A rows 1-5 reclassified).
- **P7-R corrected — my error (blocker 2).** Rev 7 claimed a post-marker submit refusal "writes
  NOTHING". That is true of the *stage* and FALSE of the *command*: `stage_send::run`'s `Err` is
  caught at `inline.rs:909-914`, which calls `terminalise_inbox(… "INLINE_SEND_ERROR" …)` →
  `PROCESSING→REJECTED` + audit. **My own Appendix A row 36 lists that exact entry point**, so the
  spec contradicted itself and the differential harness would have failed on the very first
  fixture. §3.1/§3.4/§4.2/R6-9 now pin the real command-level behaviour; what is deferred to CS-5
  is only the **reservation-side** normalization (hold + STOP), never the inbox terminalise.
- **Appendix A.5 becomes an executable closed type (blocker 3):** one Rust form,
  `Variant(PayloadStruct)` for every branch, names reconciled with §2/§3/§5.2/§6 (`SendIntent`,
  `Record(RecordPlanV1)`), payload fields spelled out, the Held/rollback case expressed as an
  `ApplyOutcome`, and two reachability corrections — `ApplyNotSubmitted` is **unreachable**
  (`stage_send.rs:826`: "a `NotSubmitted` certainty … never reaches record") and
  `InboxNewReleaseDelete` leaves the plan set with the shell boundary (its two audits
  `handler.rs:749`/`:776` go with it).
- **Determinism completed (blocker 4):** the six columns written with an *explicit*
  `CURRENT_TIMESTAMP` and **no** `DEFAULT` (`ingress_inbox.processed_at`,
  `fiscal_documents.signing_inputs_pinned_at` / `submission_attempted_at` / `first_kvt1_at`,
  `offline_codes.consumed_at`, `transport_trace.completed_at` — each verified: 0 defaults, 1-5
  explicit write sites) are added; the derivation rule now scans **both** idioms. A.4's
  "may-or-may-not-exist" wildcard is **withdrawn**: under one fault schedule both twins must
  behave identically, so best-effort rows are COMPARED — a wildcard there would mask a lost
  forensic audit.

Rev 7 changelog (audit round 6):
- **ONE write door (blocker 1):** `StorePort` is reduced to TWO methods — `load_view` and
  `apply(TransitionPlanV1) -> ApplyOutcome`. `SendIntent { facts }` returns through
  **`ApplyOutcome::SendIntentCommitted(receipt)`** (the auditor is right: `apply` already has a
  return channel); the engine keeps the envelope. `record_preflight_refusal` is GONE — see the
  next item, which removes the need for it entirely.
- **P7-R re-grounded and corrected (blocker 3):** rev 6's in-process normalization would have
  been a **behaviour CHANGE**. Live code (`stage_send.rs:1932-1941`) treats a post-marker
  submit refusal as *"unreachable by construction (fixed binding + the SAME envelope moved to
  the wire)"*, **fails closed writing NOTHING**, and lets BOOT normalize the resting
  `CALL_STARTED` — with an explicit in-code note that *"the STOP hardening is a follow-up"*
  (D-FIX-D). CS-4 reproduces that byte-for-byte; the sealed `UnobservedStartedFacts` exists to
  make terminalise/reauthorize **unconstructible**, not to introduce a new write. The in-process
  hardening is named as a CS-5 semantic PR (§3.4) so it is not lost — and cannot be smuggled
  into a behaviour-neutral slice.
- **Reducer owns the record policy — with zero type moves (blocker 4):** re-grounding found that
  `prro-domain` **already owns the whole delivery/evidence vocabulary** (2476 lines:
  `delivery/mod.rs` 1215 + `delivery/evidence.rs` 731) — `classify` (`mod.rs:908`),
  `ObservedOutcomeV1` (`:1136`), `EvidenceDiscriminant::from_evidence` (`evidence.rs:211`),
  `SubmissionEvidence` (`:793`), bindings, retry classes, `NodeEffect`. So `RecordPlanV1`
  carries reducer-computed DOMAIN values; nothing moves, and no lockstep re-implementation is
  needed (§5.1, §6.3).
- **Inventory closed IN this spec (blocker 2):** Appendix A is the grep-complete mutation
  inventory — 220 candidate sites from an 8-way parallel enumeration, filtered by three
  adversarial critics (completeness / reachability / crash-boundary), yielding 39 durable sites,
  ~28 read-only probes, 19 multi-commit sequences, 12 best-effort writes and the DDL-level
  effects that ride the envelopes. §5.1 is closed ON it; R6-14 becomes a *drift* gate.
  **It corrected three of this spec's own claims:** sign-pin re-entry is not read-only,
  `KvtAdvanceFromKvt1` is unreachable from fiscalize, and the FN wedge is enforced by a SQL
  trigger rather than by Rust.
- **Hardening:** `authorize_submission` cross-checks `receipt.document_id == facts.document`
  (+ wrong-document canary, zero wire); the clock/ID seam is split honestly — in-process sites
  are re-seamed through `EnvPort`, DB-side `CURRENT_TIMESTAMP` columns are normalized with a
  schema-derived column list (§7.2), because a seam there would need a migration and CS-4 is
  zero-migration.

---

## 0. What this spec decides, in one paragraph

Ten invoker families mutate per-FN durable state under three serialization regimes, admission is
scattered across six layers, and `node_state.mode` carries seven semantic axes in one enum. CS-3
built the durable rails. Spec #6 defines the **thin per-FN coordinator**: ONE uniform command
lifecycle with a normative phase machine (refusal and post-marker paths included), ONE total
**phase/event reducer** returning plans for approvals AND refusals, **ONE write door**
(`StorePort::apply`) over the inventory-closed `TransitionPlanV1`, the **#4B-literal capability
flow** with sealed post-wire and post-marker authority values, and a numeric anti-god-object
budget enforced by tests. CS-4 ships a **CompatibilityExecutor** routing exactly ONE command
(`fiscalize`); other families migrate one-at-a-time in CS-5. Behaviour-preserving by
construction — proven by the moat, the deterministic twin-DB + transcript harness, and §9.

---

## 1. Ground truth (code-grounded 2026-08-27, `main = 4074ed96`)

### 1.1 The ten invoker families and their serialization today

| # | family | entry | driven by | lock |
|---|--------|-------|-----------|------|
| a | inline write path | `inline.rs:643 run` | ingress `handler.rs:651` via `inline_binding.rs:124`; auto-Z `auto_z.rs:268` | **fn_gate** (`inline_binding.rs:116`, held across the WHOLE `inline::run`) |
| b | offline drain | `backlog_drain.rs:674` | supervisor → `app.rs:792` | **recon mutex** (`app.rs:789`) |
| c | return-online probe | `return_online_probe.rs:231` | `app.rs:1089` + `supervisor.rs:1626` | **none** (bare CAS `:371`) |
| d | boot reconciliation | `boot_phase.rs:1859`; `reservation_boot_pass.rs:204` | `App::reconcile_pending` ← `supervisor.rs:204` | **recon mutex** (`app.rs:535`) |
| e | online convergence | `online_convergence.rs:125` | `supervisor.rs:1217` | **fn_gate** (`app.rs:882`) |
| f | auto-Z | `auto_z.rs:90` | `supervisor.rs:1315` | **fn_gate** (`app.rs:915`) |
| g | held-evidence probe | `held_evidence_probe.rs:110` | `supervisor.rs:1124` | n/a — verified read-only |
| h | operator/admin | `admin.rs:380/512/620/741/827/940` | CLI `main.rs:574..706` | **none** (mode-CAS fail-loud) |
| i | code replenish | `offline_code_replenish.rs:207` | `admin.rs:1685/1752` | **fn_gate** (`:217`) |
| j | shared committers | `sent_not_found.rs:67`, `kvt2_confirm.rs:677`+, `shift/transition.rs:59` | from (b)(d)(e) | inherits caller's |

Locks disjoint, no mutual exclusion (`fn_gate.rs:57-65`, "unification DEFERRED to A2.4");
(c)/(h) lock-free. This spec is the A2.4 discharge.

### 1.2 Mode overload — 17 write sites / 7 semantic axes; `CryptoDegraded` read
(`stage_acquire.rs:364`) with no in-crate writer. Axes-split = spec #1, executed CS-5.

### 1.3 What already exists (the coordinator's foundations)

**CS-3 rails, LIVE since S7-1 (#336):** `authorize_submission` (`delivery_reservation.rs:530`;
sealed non-Clone `Authorization` `:332`) · `AttemptObservation` (`:407`, non-Clone; identity set
= `reservation_id, document_id, attempt_no, authorized_generation, envelope_hash,` binding) ·
`record_outcome` (`:668`) · `apply_outcome` (`:854`; fence CAS `:903`; a stale generation is a store-level
no-op — `applied = false`, toothed PR #392; what the COMMAND does next is §5.1.3) · `apply_orchestration.rs:198` (single apply funnel) · `submit::submit_authorized`
(the ONE wire door) · `complete_operator_pending` (`:1341`) · `ACTIVE_FENCE_STATE_PREDICATE`
(`:190`).

**`prro-domain` already owns the delivery/evidence vocabulary** (2476 lines total;
`delivery/mod.rs` 1215 + `delivery/evidence.rs` 731) — this is load-bearing for §5.1/§6.3:
`DpsProtocolBinding` + version/revision newtypes (`mod.rs:36-79`) · `EnvelopeHash` (`:79`) ·
`BoundedText`/`DecodedResponseDigest`/`GrpcStatusDigest` · `SubmissionCertainty` (`:231`) ·
`ResponseProvenance` (`:257`) · `ActiveRetryClass`/`HydratedRetryClass` (`:286`/`:325`) ·
`NodeEffect` (`:362`) · **`PreflightRefusal` (`:398` — genuinely PRE-marker: `PreconditionFailed`
/ `SigningFailed`)** · `NoResponseCause` (`:407`, incl. `CrashedBeforeObservation` `:416`) ·
`SubmissionEvidence` (`:793`, with the rule at `:791`: *after the marker, even a crash ⇒
`Started{NoResponse(CrashedBeforeObservation)}`*) · `classify` (`:908`) · `ObservedOutcomeV1`
(`:1136`) · `EvidenceDiscriminant::from_evidence` (`evidence.rs:211`).
**Schema coupling to know:** `NoResponseCause::as_str` is *byte-identical to migration 036's
`IN (...)` list* (`evidence.rs:85-96`), enforced by triggers (`036:146`, `038:73`) — therefore a
NEW evidence cause requires a MIGRATION, which CS-4 forbids (§8.2).

**Dead-on-the-path module — explicitly OUT of the inventory:** `services/write_path/mac_recovery.rs`
has FOUR tx envelopes (`:411` MR-CLAIM counter CAS, `:478` MR-PERSIST 4-write, `:587`/`:625`
audit-only) and **none is reachable from fiscalize**: CS-3 S7-1 (R3) deleted the W10.4 loop, so
`stage_send::run` (`:1458-1469`) is one line (`run_one_attempt`, `_sign_ctx` unused) and a
`-12`/MacRecovery leaf is recorded as a `MacReseedPending` HOLD instead of re-signing.
`run_mac_recovery` has ZERO production callers; the only live symbol from the module is the PURE
`regex_extract_store_hash` (`delivery_reservation.rs:1484`, operator MacReseed guard-B — no
writes). Appendix A therefore lists it under "not reachable", and CS-4 **must not** model those
four envelopes: modelling a dead path would put unreachable variants in the plan enum and give
the harness nothing to compare.

**CS-4d doc-drift list:** `stage_send.rs:13/:20/:553/:609/:641` (stale ER allowlist; `:1620` is
the truth) · `inline.rs:1073`/`:1099` ("UnimplementedWritePath-bound in prod" — false since
A2.4) · **the MAC-recovery vocabulary** (`mac_recovery.rs:4-6/:52-56/:305-338` describe a
caller-side one-shot loop that no longer exists; the fuzzer's U1 D4 comments
`invariant_fuzzer.rs:461-470` and `:6086-6094` cite the deleted guard at `stage_send.rs:951/970`
— bd `PRRO_GATE-26j`; the generative `send_delta <= 1` bound still bites a re-added second wire,
so this is a stale-rationale fix, not a coverage hole) · **three more found by the Appendix-A
sweep**: `stage_finalize.rs:6-12` (module header claims a seed advance — stale since A.3, see
`:286-300`), `dispatch.rs:208-211` ("fire-and-forget" — the audit's error actually PROPAGATES,
A.4), and the `stage_send` comments still describing the fused
`fiscal_documents::transition_to_offline_local_ack_tx` as the invariant source (that fn has zero
call sites, A.1.b). `stage_finalize.rs:87` DORMANT is legitimate.

### 1.4 Admission scatter — six layers: `convert.rs:987/1043/1099/964` ·
`inline.rs:770/779/790` · `stage_acquire.rs:293-830` · fence sites (`stage_sign.rs:1116`,
`stage_offline_ack.rs:202`, `backlog_drain.rs:2789`, `offline_code_replenish.rs:289/447`) ·
per-family preconditions · admin guards.

---

## 2. Target model — vocabulary

**FnCommand** (CS-4 routes ONLY `Fiscalize`):

```
Fiscalize(FiscalizeIntake)    — family (a); THE CS-4 command
DrainTick · ProbeReturnOnline · BootReconcile · ConvergeTick · AutoZTick
OperatorResolve(..) · AdminSetConnectivity(..) · ReplenishCodes(..)      — CS-5
```

Unrouted commands decide `Defer(NotRoutedUntilCs5)` — total from day one; no
`todo!`/`unreachable!`/accidental `Apply` (R6-13).

**`FiscalizeIntake`** — pure: `fiscal_number`, domain `RequestId`, `doc_type`,
canonical-payload bytes + hash, idempotency facts; never the `InboxRow`. Projection to
`FiscalizeCommand` is fallible (§4.2 row 1). The Z-lane carries wire intent at intake; the lazy
BEGIN is a nested command the machine issues itself.

**`LegacyFnStateView`** — the named compatibility projection (today's durable truth verbatim;
`mode: NodeMode` carried AS a legacy field, never called an axis). Replaced by spec #1's axes
view in CS-5 behind the same `impl AdmissionView` bound.

**Ports — exactly FIVE traits, and exactly ONE write door:**

**These declarations compile.** They are copied from
`docs/superpowers/specs/2026-08-27-spec6-port-skeleton.rs`, which builds with zero warnings and
passes its 16 tests on the pinned toolchain with **no dependencies at all**:

```
$ rustc --edition 2021 --test docs/superpowers/specs/2026-08-27-spec6-port-skeleton.rs -o /tmp/skel && /tmp/skel
running 16 tests
test tests::a_breach_stops_the_lane_at_every_apply ... ok
test tests::a_store_failure_follows_its_disposition ... ok
test tests::an_unmapped_triple_is_refused_not_advanced ... ok
test tests::best_effort_abort_always_reaches_the_mandatory_terminalise ... ok
test tests::every_closed_variant_is_used_by_the_matrix ... ok
test tests::happy_path_consumes_the_capability_and_the_cas_tuple ... ok
test tests::incoherent_authorization_refuses_before_any_wire_call ... ok
test tests::matrix_is_exactly_the_spec_table ... ok
test tests::p7r_wire_refusal_owes_exactly_the_inbox_terminalise ... ok
test tests::p8_authority_mismatch_terminalises_in_lane ... ok
test tests::pre_marker_refusal_runs_the_mandatory_terminalise ... ok
test tests::pre_marker_replay_kinds_are_not_refusals ... ok
test tests::production_shaped_future_is_send ... ok
test tests::store_err_disposition_is_exactly_the_spec_table ... ok
test tests::the_same_plan_differs_by_phase ... ok
test tests::wrong_fn_lease_is_a_typed_refusal_with_zero_writes_in_both_lanes ... ok
test result: ok. 16 passed; 0 failed
```

```rust
// AFIT + `impl Future + Send`, consumed GENERICALLY. Not `dyn`: `async fn` in a trait is
// dyn-incompatible on 1.95 (E0038), and `prro-engine` may not add `async-trait`
// (deps = `prro-domain` only). Generic monomorphisation costs nothing here — there is one
// production wiring per port and fakes in tests.
// Copied from the skeleton, byte-for-byte in shape: the traits are `: Sync` (the executor
// holds `&S`/`&D` across awaits) and every returned future is `+ Send` — that pair is what
// makes the production-shaped executor future `Send` (skeleton test
// `production_shaped_future_is_send`). `apply` takes the PHASE, because §5.1.3's matrix is
// keyed on it (round-10 fix: rev-10's §2 omitted the argument the skeleton already had).
pub trait StorePort: Sync {                             // 2 methods. THE write door.
    fn load_view(&self, fn_id: FiscalNumber)
        -> impl Future<Output = Result<LegacyFnStateView, StoreError>> + Send;
    fn apply(&self, phase: Phase, plan: TransitionPlanV1)
        -> impl Future<Output = Result<ApplyOutcome, StoreError>> + Send;   // ApplyOutcome: §5.1.1
}
pub trait RawDpsPort: Sync {                            // bytes only (#4B §6 verbatim)
    fn submit(&self, envelope: &BoundSignedEnvelope)
        -> impl Future<Output = Result<WireReply, PortRefusal>> + Send;
    fn probe(&self, q: &ProbeQuery)
        -> impl Future<Output = Result<ProbeReply, PortRefusal>> + Send;
}
pub trait SignPort { /* the P3 crypto step; no tx */ }
pub trait EnvPort  { fn now(&self) -> Timestamp; fn new_document_id(&self) -> DocumentId;
                     fn new_reservation_id(&self) -> ReservationId; }
pub trait TelemetryPort { /* OPTIONAL, non-fiscal, fire-and-forget */ }

// The executor is generic over the ports — that is what makes AFIT legal here.
pub struct CompatibilityExecutor<S: StorePort, D: RawDpsPort, G: SignPort, E: EnvPort> { .. }
```

`ApplyOutcome` is declared **once**, in §5.1 — this section deliberately does not restate it
(the rev-8 duplicate is what let the two drift).

Fiscal audit never rides `TelemetryPort`: it lives inside the plan's envelope (V1) / the plan's
audit list (V2).

### 2.5 The coordinator boundary (blocker 1 — the structural decision)

**IN scope (the command).** The coordinator runs from an existing `FiscalizeIntake` — projected
from an `InboxRow` the caller already inserted — through the command's terminal (ACK, a refusal,
or a hold). Everything in §3.1's ladder, including the nested B10 lazy-BEGIN (which `inline`
mints itself, `inline.rs:1700`), is inside.

**OUT of scope — SHELL EFFECTS, explicitly not `TransitionPlanV1`:**
- the ingress intake insert and its two seam audits (`handler.rs:642`, `:673`, `:715`) — they run
  BEFORE `write_path.fiscalize` and are the ingress adapter's, not the FN machine's;
- the `NotImplemented` release delete and its two audits (`handler.rs:741`, `:749`, `:776`);
- the **auto-Z prelude**: its own synthetic inbox mint (`auto_z.rs:240`) and its
  `AUTO_Z_QUIESCENCE_PENDING` audit (`auto_z.rs:146`) — **but NOT its quiescence finalizes**.
  Round-8 resolution of the rev-8 contradiction: the straggler finalizes go through
  `StorePort::apply(FinalizeAck)` **even when the shell drives them**, so that every
  document-state mutation on this FN stays behind the ONE write door and inside R6-6/R6-14's
  scope. The shell may CALL the plan; it may not write documents itself. Only the audit above
  remains a direct shell write.
Appendix A rows 1-5 are reclassified accordingly (banner at A.1); they stay in the appendix
because the harness still has to reproduce them, but they are the *shell's* obligations.

**The lease rule (this is what removes the deadlock).** The coordinator **NEVER acquires the FN
gate**; it takes an engine-side **`FnLeaseProof<'a, 'g, G>`** — a branded proof that **borrows an
`AdapterLeaseToken<'g, G>`, which itself borrows the adapter's live guard of type `G`** (round-10 fix: rev-9's
token stored only a `FiscalNumber`, so `mint(fn); drop(guard); run(&token)` type-checked and the
"cannot outlive the guard scope" claim was FALSE — it is now enforced by the borrow). Two
properties the raw guard did not have:
the engine **never names a tokio type** (purity rule intact), and a guard taken for FN-B cannot
be passed for FN-A — the executor asserts `lease.fiscal_number() == cmd.fiscal_number` and the
skeleton's `wrong_fn_lease_is_a_typed_refusal_with_zero_writes_in_both_lanes` test demonstrates
the catch. The adapter side keeps
today's shape (`inline::run(… _fn_gate: &OwnedMutexGuard …)`, `inline.rs:643`). Both live
callers already hold the lease —
the ingress binding (`inline_binding.rs:116`) and **auto-Z (`app.rs:915`, which then calls
`inline::run` directly)**. Had the executor acquired the lease itself, routing auto-Z through it
would have self-deadlocked on a non-reentrant `tokio::sync::Mutex`. Pinned by **R6-16** (static
scan: zero `acquire_fn_gate` in `prro-engine` and in the coordinator adapter) plus a directed
deadlock canary (drive the coordinator from a caller that already holds the lease; a
self-acquiring executor hangs and the 5 s bound REDs it).

**Consequence for §8.1:** "the only non-test-support caller of `inline::run` is the coordinator
adapter" holds with TWO callers of the *coordinator* — the ingress binding and auto-Z — each
carrying its own lease. Neither reaches `inline::run` directly after CS-4c.

---

## 3. Command lifecycle

### 3.1 The normative fiscalize phase machine

Grounded: intake outcomes `stage_acquire.rs:40-47` (single envelope `:6/:29`, plus the separate
snapshot-reload reject envelope `:145`); pre-acquire order `inline.rs:770/779/790 → :802`; sign
`stage_sign.rs:273/:545`, q5u at build `:510`; send `stage_send.rs:1597/1620-1631/1916/1992`,
post-marker refusal `:1932-1941`; Z `z_builder.rs:98` + `inline.rs:1831-1841`; terminalisers
`inline.rs:375`/`:562`; KVT `kvt2_advance.rs:294`/`:384`. Full mutation set: **Appendix A**.

**Pre-tx phases (live order):**

| phase | nature | on refusal |
|-------|--------|-----------|
| F-project | pure `intake → FiscalizeCommand` (`build_canonical`) | §4.2 row 1 |
| F-gates | pure: close-reserve (`inline.rs:770`), time budgets (`:779`) — T2/T3 | §4.2 row 2 — inbox stays `NEW`, **effects = None** |
| F-begin (conditional) | lazy `DocType 9 BEGIN` nested command (`:790`, B10): a full P1..P5 ladder for the BEGIN doc first | the BEGIN's own ladder |

**Main tx ladder:**

| # | phase | durable IN | port · tx | durable OUT | crash-resume | conflict class |
|---|-------|-----------|-----------|-------------|--------------|----------------|
| P1 | intake+acquire | inbox `NEW` (or replay) | Store · **tx A** (ONE envelope: lease CAS + guard matrix + mint) | `Proceed` / `Resumed` / `Noop` / `Rejected` | B1 reaper; boot | none in CS-4 — the guard decides in-tx (§5.4) |
| P1′ | snapshot-reload reject | inbox `NEW`, stale snapshot | Store · **own tx** (`stage_acquire.rs:145`) | inbox `REJECTED` + forensic payload | reaper | none in CS-4 (§5.4) |
| P2 | sign-pin | doc `PREPARED` | Store · **tx B** (`:273`) | signing pin | boot resumes `PREPARED` | none in CS-4 — a pin refusal is an `EmptyCommit` kind |
| P3 | build+crypto | (reads pin) | Sign · **no tx** | none; **q5u defect detected here** (`:510`) | nothing durable | n/a |
| P3-abort-a | defect abort (doc) | doc `PREPARED` | Store · **best-effort tx** | doc `ABORTED` | idempotent re-run | post-sign (terminal) |
| P3-abort-b | defect abort (inbox) | inbox `PROCESSING` | Store · **mandatory tx** — `TerminaliseInbox(Processing)` (`:375` via `:865`) with the doc-abort fallback inside | inbox `REJECTED` + audit | reaper re-drives (`:477` fail-loud) | post-sign (terminal) |
| P4 | sign-persist | doc `PREPARED` + pin + artifacts | Store · **tx C** (`:545`) | doc `SIGNED` | boot resumes `SIGNED` | post-sign — NEVER re-mint |
| P5 | offline fork | doc `SIGNED`, offline lane | Store · tx | `OFFLINE_LOCAL_ACK` | boot/drain | post-sign |
| P6 | send-intent | doc **`SIGNED` or `OFFLINE_LOCAL_ACK` ONLY** (`:1620-1631`; **ER re-authorization BANNED**) | Store · **tx D** = `apply(SendIntent{facts})` → `SendIntentCommitted(receipt)` | doc `SENDING` + `CALL_STARTED` | boot: `resume_crashed_reservation` → `SubmittedUnknown` + STOP; ZERO re-send | pre-marker: typed `EmptyCommit` kinds only, no retry; **post-CALL_STARTED from the receipt onward** (§5.4) |
| P7 | wire | `CALL_STARTED` | RawDps · **no tx** — `submit_authorized` (§6.1) | sealed `AttemptObservationFacts` | P6's resume | post-CALL_STARTED |
| **P7-R** | **post-marker submit refusal** (an incoherent receipt at the §6.1 coherence gate; or the adapter's live-binding `PortRefusal` — reachable if the port was reconfigured) | `CALL_STARTED`, doc `SENDING` | **no wire; ONE tx** | **Reservation and node untouched** — the reservation rests `CALL_STARTED`, the fence stays up (no new issuance), the doc rests `SENDING`; **the INBOX IS terminalised**: `stage_send`'s `Err` is caught at `inline.rs:909-914` → `RefusalTerminalise{event=INLINE_SEND_ERROR}` (the `inline.rs:389` envelope: `PROCESSING→REJECTED` + audit; the doc is NOT aborted — the `WHERE` at `:410` excludes `SENDING`). Net durable shape = a `SENDING` doc beside a `REJECTED` inbox — the documented intentional audited divergence (INV-8) | the reservation is resolved LATER by boot: `reservation_boot_pass` → `normalize_one` → `resume_crashed_reservation` + trace completion + recovery audit (`reservation_boot_pass.rs:121`), writing `NoResponse/CrashedBeforeObservation` + `SubmittedUnknown` + `PENDING_APPLY` + STOP | post-CALL_STARTED — **never reauthorize, never re-wire**; the inbox terminalise is the ONLY in-process write |
| P8 | record | `CALL_STARTED` + sealed facts | Store · **tx E** = `apply(Record{..})` | `OUTCOME_OBSERVED + PENDING_APPLY` + trace completion + audit (+ node effect) | boot pass | authority miss = HARD error → `INLINE_SEND_ERROR` terminalise (§5.1.3) |
| P9 | apply | `PENDING_APPLY` | Store · **tx F** (`apply_recorded_outcome` `:1992`) | released (`SENT`+sfn+seed) or `HeldNotAutoRelease` | boot pass | stale → no-op, the command continues on the record-time decision; hold → `202`; breach → STOP/RMR |
| P10a | online confirm | doc `SENT` | RawDps · **no tx** (`probe`) | none | convergence | post-CALL_STARTED (read-only) |
| P10b | KVT advance | `SENT` only — `kvt2_advance.rs:294` (Envelope 1a). Envelope 1b (`:384`) is **unreachable from fiscalize** (`inline.rs:1029` passes `DocState::Sent` literally) and is reserved in A.5 | Store · tx | `KVT1` **and** `KVT2` in ONE envelope (`:306` CAS stamps `first_kvt1_at`, `:319` CAS, `:333` holds reset, `:335` audit) | convergence/drain/boot | post-sign |
| P10c | finalize | `KVT2` | Store · tx | `ACK` | same owners | post-sign |

**Z-lane** (forks at F-project): **PZ-1a** — `ZStragglerFinalize{document}` **one committed tx
per straggler** (`z_builder.rs:98`: only `KVT2` is inline-finalizable; MAC-chain order) →
**PZ-1b** — re-read; if any blocking receipt remains ⇒ durable refusal §4.2 row 3 (autocommit
audit `inline.rs:1858` **then** the terminalise tx — two commits, §7.2 boundary) → **PZ-2**
aggregation (reads; pure derivation) → **PZ-3** `build_z_canonical` (pure) → joins at P1.

Consequences (pinned §9): one plan per tx-phase; tx D never merges with the wire, the wire never
with tx E; no phase re-authorizes an `ERROR_RETRYABLE` doc (R6-12); PZ-1a finalizes are
first-class plans; **P7-R writes exactly one plan — the inbox terminalise — and nothing on the
reservation/node/doc** (R6-9 canary).

### 3.2 Executor semantics

CS-4 ships the **CompatibilityExecutor**: the FN scheduling lease is held across the ENTIRE
command — F-project through P10c, INCLUDING the nested F-begin ladder (the live
`inline_binding` span). Normative **Actor V1** (binding CS-5 target): release after durable
`CALL_STARTED`; the in-flight window admits read-only + monotonically tightening safety
transitions only; the wire outcome returns as a generation-fenced event; new issuance is denied
by the durable reservation fence.

### 3.3 Other rules: CS-3 durable spine, **zero migrations**; spec #2 crash semantics verbatim
(reservation pass before the per-FN boot loop — canary in `s7_boot_reservation_pass.rs`); W6
shutdown contract verbatim (`w6_shutdown_leases.rs`).

### 3.4 Named deferral — the P7-R in-process hardening (NOT CS-4)

**Precisely scoped (round-7 correction).** What is deferred is the **reservation-side**
normalization ONLY. The inbox terminalise already happens in-process today (`inline.rs:913`) and
CS-4 reproduces it verbatim; it is NOT deferred and must not be removed.

What IS missing today: the reservation rests `CALL_STARTED` until the next boot, with no
in-process hold and no STOP — the live code says exactly that and calls it **"a follow-up"**
(`stage_send.rs:1934`, D-FIX-D). Adding an in-process `NormalizeStartedWithoutObservation`
(tuple CAS → `SubmittedUnknown`/`PENDING_APPLY`, node STOP, trace completion, recovery audit,
mirroring `reservation_boot_pass.rs:121`) is a **semantic improvement**, not a refactor: it
changes what rests durable between the refusal and the next boot, and it narrows a window in
which the FN is fenced but not visibly halted. Per the LOCKED test-gate rule (a semantic bugfix
ships in its OWN PR with a NEW regression, never inside a behaviour-neutral slice) it is
scheduled as a **CS-5 item**, with the variant pre-named so it lands as an addition. CS-4 must
NOT implement it; R6-9's canary pins today's exact split (inbox terminalised; reservation/node
untouched) so neither half can drift by accident.

---

## 4. The decision surface — a total phase/event reducer

```rust
pub fn decide_intake(intake: &FiscalizeIntake, view: &impl AdmissionView) -> IntakeDecision
pub fn decide(cmd: &FnCommand, view: &impl AdmissionView) -> Decision
pub fn decide_phase(cmd: &FnCommand, phase: Phase, event: PhaseEvent,
                    view: &impl AdmissionView) -> PhaseDecision
    // Total over (phase, event); impossible pairs = typed InvariantBreach, never a panic.
    // Events: SignArtifacts, SignDefect(q5u), SendIntentCommitted(receipt), SubmitRefused,
    // AttemptObserved(sealed), ConfirmObserved, ApplyOutcome, StragglerFinalized, …

pub enum Decision {
    Apply(TransitionPlanV1),
    Refuse { reason: DenyReason, disposition: RefusalDisposition,
             effects: Option<TransitionPlanV1> },   // None ⟺ disposition == StaysNew (R6-3)
    Defer(DeferReason),                             // no durable effect; CS-4: NotRoutedUntilCs5
}
```

The executor sequences; it never composes writes. Stage guards stay as **fail-loud backstops**
(a backstop firing where the domain said proceed = coincidence violation, surfaced loudly;
R6-3 drives every §4.2 fixture class through BOTH deciders — byte-identical reason AND
disposition). Backstop removal is CS-5, per family.

### 4.2 Normative refusal-disposition table

| row | refusal class (live representative) | inbox disposition | doc effect | other durable effects |
|-----|--------------------------------------|-------------------|-----------|----------------------|
| 1 | projection refusal (`build_canonical`) | terminal `REJECTED` via `TerminaliseInbox(PreAcquire)` (`inline.rs:562`) | none | audit only where the live path writes one |
| 2 | **T2/T3 gates** (`inline.rs:770/:779`) | **stays `NEW`**; same-key retry legal | none | **none** (`effects: None`; 503-class code only) |
| 3 | **Z quiescence pending** (after PZ-1a commits) | autocommit audit (`inline.rs:1858`, swallowed) **then** terminal `REJECTED` tx; retry needs a **NEW idempotency key** | none | PZ-1a straggler finalizes REMAIN committed |
| 4 | q5u sign defect (P3 → P3-abort-a/b) | terminalised (mandatory tx, fallback abort inside) | doc `ABORTED` | audit per live path |
| 5 | in-tx acquire refusals (`stage_acquire` matrix) | `Rejected` inside tx A | none, or the legal non-issued row per A.3 | audit (in-tx) |
| 5′ | snapshot-reload reject (`stage_acquire.rs:145`) | `REJECTED` in its OWN tx | none | forensic payload |
| 6 | post-SENT escalations (RMR family) | n/a (doc-level) | doc → RMR; possibly multi-tx (cohort cancel, seed rewind — 2nk) | node STOP/BLOCKED + Critical audit |
| 7 | **P7-R post-marker submit refusal** (`inline.rs:913`) | **terminal `REJECTED`** + audit (`RefusalTerminalise{INLINE_SEND_ERROR}`; the doc-abort arm does NOT fire — `:410` excludes `SENDING`) | doc rests `SENDING` | **NONE on the reservation/node** — it rests `CALL_STARTED`, fence up; boot normalizes (§3.1/§3.4). Net shape: `SENDING` doc + `REJECTED` inbox (intentional audited divergence, INV-8) |

Byte-level equivalence per fixture class = the harness (R6-3/R6-4). Priority order, purity,
totality: spec #1 verbatim; HOLD never applies to mandatory drain. In-lease cash and in-tx shift
invariants remain plan preconditions (`InvariantBreach` at apply), not admission rules.

---

## 5. The plan type

### 5.1 `TransitionPlanV1` — the executable closed type (blocker 3)

Appendix A is the *evidence*; **this is the type**. Every variant carries a payload struct with
its full inputs — no bare markers — and the names here are the ones §2/§3/§5.2/§6 use.

```rust
// prro-engine. ONE variant per durable commit boundary INSIDE the coordinator boundary (§2.5).
pub enum TransitionPlanV1 {
    // ── acquire ─────────────────────────────────────────────────────────────
    AcquireSnapshotReloadReject(SnapshotRejectPlan), // stage_acquire.rs:145
    AcquireProceed(AcquireProceedPlan),              // :215 Proceed
    AcquireResume(AcquireResumePlan),                // :215 Resumed
    AcquireReject(AcquireRejectPlan),                // :215 Rejected (16 callsites)
    // ── sign ────────────────────────────────────────────────────────────────
    SignPinFresh(SignPinFreshPlan),                  // stage_sign.rs:273
    SignPinReentry(SignPinReentryPlan),              // :273 via :330/:379 — NOT read-only
    SignPersist(SignPersistPlan),                    // :549
    SignDefectAbort(SignDefectAbortPlan),            // :833  (q5u)
    // ── offline lane ────────────────────────────────────────────────────────
    InboxSyntheticBeginInsert(SyntheticBeginPlan),   // inline.rs:1700 (B10; minted by inline)
    OfflineAckCommit(OfflineAckPlan),                // stage_offline_ack.rs:196 happy
    OfflineAckUnstampedAbort(OfflineAckAbortPlan),   // :196 (:422/:437)
    OfflineAckRefused(OfflineAckRefusedPlan),        // :196 (:594)
    // ── send / record / apply ───────────────────────────────────────────────
    SendIntent(SendIntentFacts),                     // stage_send.rs:1597 → SendIntentCommitted
    SendIntentSignerRefusedAudit(SignerRefusedPlan), // :1690
    Record(RecordPlanV1),                            // :1185  (§5.2)
    ApplyAcceptedOnlineIssuance(ApplyAcceptedPlan),  // apply_orchestration.rs:215
    ApplyRejectedPreSent(ApplyRejectedPlan),         // :215
    ApplyErrorRetryable(ApplyErrPlan),               // :215  (-13/-14 FnConfigError)
    ApplyHeldTransient(ApplyHeldPlan),               // :215  hold leaf → `Held`; writes NOTHING
                                                     // (delivery_reservation.rs:1002 — the tx
                                                     // rolls back; STOP rode in `Record`)
    // ── kvt / finalize ──────────────────────────────────────────────────────
    KvtAdvanceFromSent(KvtAdvancePlan),              // kvt2_advance.rs:294 (Envelope 1a)
    FinalizeAck(FinalizePlan),                       // stage_finalize.rs:249; also ×N in the
                                                     // Z-quiescence pass (z_builder.rs:136)
    // ── refusal / escalation ────────────────────────────────────────────────
    PreAcquireTerminalise(TerminalisePlan),          // inline.rs:576
    RefusalTerminalise(RefusalTerminalisePlan),      // inline.rs:389
    EscalateShiftToManualRecon(EscalatePlan),        // backlog_drain.rs:2513
    // ── in-boundary autocommit audits ───────────────────────────────────────
    Audit(AuditPlan),                                // inline.rs:831 · inline.rs:1858 ·
                                                     // dispatch.rs:226 · apply_orchestration.rs:171 ·
                                                     // backlog_drain.rs:2493
}                                                    // 25 variants.

// Payload types: declared ONCE, in §5.1.2 — not restated here (round-10 fix: the two copies
// had already drifted, e.g. one `AcquireProceedPlan` carried `snapshot` and the other did not).
// ONE `Audit` variant, not five: the five in-boundary sites share ONE write set (a single
// audit_log row) and differ only in payload — Rule 2 below asks for distinct variants when the
// WRITE SET differs, not when a field differs. The crash boundary is preserved regardless,
// because it is one `apply()` call per audit, never folded into a neighbouring envelope.

// Composed INSIDE the Apply* envelopes — never its own commit:
pub enum ShiftConfirmEdge { Applied { to: ShiftState, closing_cash_kop: Option<i64> }, // :1512/:1519
                            NoopAudit,   // :1530 → :1569
                            DriftAudit } // :1544/:1501 → :1569 (Critical; the SENT commit STANDS)

// `ApplyOutcome` is declared once — §5.1.1.
```

**Structural rules the closure encodes:**

1. **One variant = one commit boundary** (a `with_immediate` envelope, or one autocommit
   statement). Appendix A's rows carry the `file:line` of every inner statement.
2. **Different write set ⇒ different variant.** Hence acquire is three variants + the separate
   `:145` envelope; apply is three; sign-pin is two.
3. **Sign-pin re-entry is NOT read-only** (A.1 row 15): a doc pinned online-shaped that re-enters
   with mode ∈ {Offline, GoingOffline} and an open session **consumes an offline code and stamps
   the doc** — `SignPinReentry { offline_stamp }` exists for exactly that.
4. **Empty-commit branches are plans-that-write-nothing** (`ApplyOutcome::EmptyCommit`), not
   absent plans: the lock was taken and the harness compares that.
5. **`Held` is the absence of a write** — the whole envelope rolls back (§5.4).

**Out of the type by the §2.5 boundary (shell effects):** `handler.rs:642` intake insert, `:673`
and `:715` seam audits, `:741` release delete with its `:749`/`:776` audits, `auto_z.rs:240`
synthetic Z inbox mint and `auto_z.rs:146` quiescence audit. **`FinalizeAck` is NOT shell** — the
auto-Z prelude invokes it through `StorePort::apply` like every other doc-state mutation (§2.5);
one plan, two callers.

**Reserved — present in the code but NOT reachable from fiscalize** (add only with a live
producer, and only under these names): `ApplyNotSubmitted` (`stage_send.rs:829-830` states it
outright: "a `NotSubmitted` certainty (a pre-wire refusal) **never reaches record**"),
`KvtAdvanceFromKvt1` (`inline.rs:1029` passes `DocState::Sent` literally), `MacRecoveryClaim` /
`MacRecoveryPersist` (dead module, §1.3), `NotAcceptedOfflineRewind` and
`ResumeCrashedReservation` (operator/boot only).

**SQL-side effects the type does NOT name but the store MUST honour (A.1.a):** four `updated_at`
triggers fire nested on nearly every UPDATE (correct only because `PRAGMA recursive_triggers` is
OFF — enabling it makes every doc-state CAS recurse), and a family of `RAISE(ABORT)` guards can
roll back a whole envelope for reasons **no Rust predicate at the callsite expresses**. The
load-bearing one: `delivery_reservation_no_replace`
(`035_delivery_reservation_call_once_and_fence.sql:63`) aborts the send-intent INSERT when **any**
doc on the same FN holds an active reservation — **"a held PENDING_APPLY on doc A wedges doc B" is
enforced in SQL, not in Rust**. The reducer's `fence` view field mirrors it for admission, but the
DDL is the authority: when the trigger fires, the envelope fails as a **`StoreError`** and
§5.1.1a applies (`INLINE_SEND_ERROR` terminalise, as today) — never "the reducer should have
known". (Rev 13 said this made `Conflict` first-class; the live path has no typed conflict here.)

### 5.1.1 `ApplyOutcome` and the fact types — the ONE declaration

```rust
pub enum ApplyOutcome {
    Applied(AppliedFacts),
    SendIntentCommitted(SendIntentReceipt), // tx D's return channel — NOT a second write door
    EmptyCommit(EmptyCommitKind),           // envelope opened, took the RESERVED lock, wrote
                                            // nothing — the KIND is load-bearing
    Held(HeldFacts),                        // HeldNotAutoRelease: the envelope ROLLED BACK;
                                            // expected, never fatal (spec #2)
    Conflict(WhichPrecondition),
    InvariantBreach(BreachFacts),
}

/// Phase-specific success facts (round-9 fix: the matrix needs them typed, not opaque).
pub enum AppliedFacts {
    Acquired   { document: DocumentId, lnd: i64, shift_edge: Option<ShiftAcquireEdge> },
    Resumed    { document: DocumentId },
    Pinned     { snapshot: SigningSnapshotRef, z_number: Option<i64>,
                 offline_stamp: Option<OfflineStamp> },
    Signed     { unsigned_xml_sha256: [u8; 32] },
    OfflineAcked { offline_fiscal_no: String, code_lnd: i64 },
    Recorded   { certainty: SubmissionCertainty, provenance: ResponseProvenance,
                 node_effect: NodeEffect },
    AppliedOutcome { server_fiscal_no: Option<String>, seed_advanced: bool,
                     shift_edge: Option<ShiftConfirmEdge> },
    KvtReached { to: DocState },
    Acked,
    BeginMinted { request: RequestId },        // F-begin, inline.rs:1700
    AbortedOnDefect { document: DocumentId },  // P3-abort doc-only commit
    OfflineRefusalCommitted { reason: DenyReason }, // P5 refusal/abort stage commit
    Terminalised { event: AuditEvent,
                   aborted: Option<AbortedDoc> },  // what the envelope's dangling-doc sweep DID
                                                   // (inline.rs:408-454) — reported, not planned
    Escalated  { to: ShiftState },
    AuditWritten { site: AuditSite },
}
pub struct HeldFacts { pub reservation_id: ReservationId, pub routing: HydratedRetryClass,
                       pub node_mode_after: NodeMode }
pub struct AbortedDoc { pub document: DocumentId, pub shift_class: bool }
pub enum WhichPrecondition { DocState, ShiftRow, ReservationGeneration, ReservationPointer,
                             SessionState, CodePoolFloor, CashFloor, InboxLease }
pub struct BreachFacts { pub which: &'static str, pub detail: BoundedText }

/// Closed set — one arm per LIVE empty-commit branch in Appendix A.2. **Twenty** arms, all
/// declared here (rev 13's block listed fourteen and left the six sign-pin kinds to a matrix row).
pub enum EmptyCommitKind {
    AcquireNoop,                    // stage_acquire.rs:215 lease miss (:224)
    AcquireSnapshotRejectLoserNoop, // stage_acquire.rs:191 — the LOSER arm returns Noop
                                    //   (the winner returns Rejected{InvalidPayload}, :179)
    PreAcquireNotNew,               // inline.rs:576, acquire_lease -> None
    SignPersistCasNotApplied,       // stage_sign.rs:556-570 — CAS != Applied ⇒ Ok(outcome)
    SignAbortTransitionNoop,        // stage_sign.rs:833-852 — the q5u abort's own tx: a
                                    //   PREPARED→ABORTED transition that is not `Applied`
    // The six live `PinResult` refusals — each commits EMPTY, then the stage returns `Err`:
    SignPinRowMissing,              // stage_sign.rs:278
    SignPinStateConflict,           // :282
    SignPinD5GateBlocked,           // :305  (503 WRITE_GATE_SIBLING_PENDING; the rest are 500)
    SignPinSnapshotIdMismatch,      // :321
    SignPinNodeStateMissing,        // :346
    SignPinLost,                    // :389
    SendDocumentMissing,            // stage_send.rs:1603/:1793
    SendStateConflict,              // :1629/:1789 (incl. the ER-allowlist refusal, R6-12)
    SendOfflineDocRoutedOnline,     // :1659 — ALSO the :1654 mode-race gate's only outcome
    SendSignedArtifactMissing,      // :1700
    SendEnvelopeBuildFailed,        // :1725/:1730/:1744/:1754
    ApplyStaleGeneration,           // apply_orchestration.rs:215, applied=false — a no-op the
                                    //   consumer never inspects (stage_send.rs:1992-1993)
    FinalizeAlreadyAcked,           // stage_finalize.rs:253
    FinalizeStateConflict,          // stage_finalize.rs:253
    FinalizeDocumentMissing,        // stage_finalize.rs:253
}
```
There is deliberately **no** `SendGoOnlineModeRace`: `stage_send.rs:1654` is a SELECT gate whose
only product is `PreOutcome::OfflineDocRoutedOnline` (verified) — inventing a second kind would
have made the matrix disagree with the code.

### 5.1.1a `StoreErrDisposition` — what a store `Err` does to the NEXT commit

A `StoreError` is **not** an `ApplyOutcome`, so §5.1.3's matrix cannot say what the command owes
when a plan's transaction failed outright. This function does. Like the matrix it is keyed on
the **phase** (rev 14): the same plan fails into different live arms in different phases.

```rust
pub enum StoreErrDisposition {
    /// Logged; the command CONTINUES as if the commit had succeeded (best-effort sites).
    SwallowAndContinue,
    /// The inbox is still `NEW` ⇒ `PreAcquireTerminalise` (which can itself answer `NotNew`).
    ThenPreAcquireTerminalise,
    /// The inbox is `PROCESSING` and ours ⇒ the mandatory `RefusalTerminalise`.
    ThenRefusalTerminalise,
    /// Post-issuance: never a blind terminalise — `ResolveReplay` (§5.1.3).
    ThenResolveReplay,
    /// No compensating commit exists — the error reaches the caller as it is.
    Propagate,
}
pub fn store_err_disposition(phase: Phase, plan: PlanKind) -> StoreErrDisposition; // exhaustive
```

| plan(s) | disposition | live arm (event) |
|---|---|---|
| `SignDefectAbort` | `SwallowAndContinue` | `stage_sign.rs:537` — the abort's whole `Result` is matched only for logging (`:855-879`); the ORIGINAL sign error continues to `INLINE_SIGN_FAIL` |
| `AcquireProceed` · `AcquireResume` · `AcquireReject` · `AcquireSnapshotReloadReject` | `ThenPreAcquireTerminalise` | `inline.rs:803-821` — the stage envelope rolled back, the inbox is still `NEW`: `terminalise_inbox_pre_acquire("INLINE_ACQUIRE_ERROR")`; `NotNew` ⇒ `ResolveAgainstLedger` |
| `SignPinFresh` · `SignPinReentry` · `SignPersist` | `ThenRefusalTerminalise` | `inline.rs:861-867` — `INLINE_SIGN_FAIL` |
| `OfflineAckCommit` · `OfflineAckUnstampedAbort` · `OfflineAckRefused` | `ThenRefusalTerminalise` | `inline.rs:870-880` — `INLINE_DISPATCH_ERROR`: the offline ack runs inside `dispatch_post_sign` (`INLINE_OFFLINE_REFUSED` is the TYPED refusal, not this) |
| `SendIntent` · `SendIntentSignerRefusedAudit` · `Record` · all four `Apply*` | `ThenRefusalTerminalise` | `inline.rs:909-915` — `INLINE_SEND_ERROR`. `ApplyError::HeldNotAutoRelease` is NOT a store failure: `stage_send.rs:1997-1998` swallows exactly that error, and it is the `Held` outcome |
| `EscalateShiftToManualRecon` | `ThenRefusalTerminalise` | `inline.rs:362-372` swallows the `Err` into the drift CODE; the `INLINE_Z_SHIFT_REJECT` terminalise (`:944`) still runs |
| `KvtAdvanceFromSent` · `FinalizeAck` @ P10c | `ThenResolveReplay` | `inline.rs:1113-1143` — the receipt is ISSUED: resolve against the ledger, terminalise (`INLINE_RESOLVE_TERMINAL`) only on a terminal verdict |
| `FinalizeAck` @ **PZ-1a** | `ThenPreAcquireTerminalise` | `inline.rs:1880-1896` — quiescence runs pre-acquire: `INLINE_Z_QUIESCENCE_ERROR` |
| `InboxSyntheticBeginInsert` | `Propagate` | `inline.rs:1700-1702` — `?`; the PARENT's inbox row is still `NEW` and stays `NEW` |
| `PreAcquireTerminalise` · `RefusalTerminalise` | `Propagate` | nothing follows a failed terminalise (`inline.rs:469-483`: "inbox row NOT terminalised", `INBOX_TERMINALISE_FAILED` replaces the original error) |
| `Audit` | `ThenRefusalTerminalise` (plan-level default) | the PROPAGATING sites: `dispatch.rs:226` → `inline.rs:877`, `backlog_drain.rs:2493` → `:944`. The swallowing sites (A.4 rows 1-5) carry `AuditPlan.swallow_errors = true`, which the executor checks first |

Rev 13 had three values and was wrong for three plans: it sent a KVT failure, a finalize failure
and an F-begin insert failure to a "mandatory terminalise". The `inline.rs:1124` it cited is the
CONDITIONAL terminalise of the resolve arm; following rev 13 would have marked an ISSUED
receipt's inbox `REJECTED` on a transient database error.

One live arm has no row on purpose: `ConfirmError::ChainSeedMismatch` (`inline.rs:1058-1091`)
escalates the FN to RMR with NO inbox terminalise, and is **dormant** — its producer was removed
(the code says so at `:1072-1076`). It gets a disposition when it gets a producer.

Pinned by `store_err_disposition_is_exactly_the_spec_table` (double entry) and, for the two lanes
the skeleton implements, by `a_store_failure_follows_its_disposition` and
`best_effort_abort_always_reaches_the_mandatory_terminalise`.

### 5.1.2 Payload types — one normative declaration

```rust
pub struct SnapshotRejectPlan     { pub request: RequestId, pub forensic: ForensicPayload }
pub struct AcquireProceedPlan     { pub intake: FiscalizeIntake, pub cmd: FiscalizeCommand,
                                    pub shift_edge: Option<ShiftAcquireEdge>,
                                    pub opening_carry_kop: i64, pub snapshot: SigningSnapshotRef }
pub struct AcquireResumePlan      { pub request: RequestId }
pub struct AcquireRejectPlan      { pub request: RequestId, pub reason: DenyReason,
                                    pub event: AuditEvent, pub severity: Severity }
pub struct SignPinFreshPlan       { pub request: RequestId, pub z_alloc: bool,
                                    pub offline_stamp: bool, pub previous_hash: Option<[u8;32]> }
pub struct SignPinReentryPlan     { pub request: RequestId, pub offline_stamp: bool }
pub struct SignPersistPlan        { pub request: RequestId, pub artifacts: SignArtifacts }
pub struct SignDefectAbortPlan    { pub request: RequestId, pub document: DocumentId,
                                    pub defect: SignDefect }
pub struct SyntheticBeginPlan     { pub fiscal_number: FiscalNumber, pub request: RequestId }
pub struct OfflineAckPlan         { pub request: RequestId, pub document: DocumentId }
pub struct OfflineAckAbortPlan    { pub request: RequestId, pub document: DocumentId,
                                    pub reason: DenyReason }
pub struct OfflineAckRefusedPlan  { pub request: RequestId, pub reason: DenyReason,
                                    pub event: AuditEvent }
pub struct SendIntentFacts        { pub request: RequestId, pub document: DocumentId,
                                    pub envelope_hash: EnvelopeHash,
                                    pub binding: DpsProtocolBinding,
                                    pub expected_doc_state: DocStatePrecondition }
pub struct SignerRefusedPlan      { pub document: DocumentId, pub variant: SignerRefusalVariant }
pub struct RecordPlanV1           { pub authority: AttemptObservationFacts,   // sealed, §6.1
                                    pub outcome: ObservedOutcomeV1,           // domain
                                    pub discriminant: EvidenceDiscriminant,   // domain
                                    pub node_effect: NodeEffect,              // domain
                                    pub trace: TraceCompletion,
                                    pub audit: PlannedAudit }
pub struct ApplyAcceptedPlan      { pub reservation: ReservationFacts,
                                    pub shift_edge: Option<ShiftConfirmEdge>,
                                    pub closing_cash_kop: Option<i64> }
pub struct ApplyRejectedPlan      { pub reservation: ReservationFacts, pub node_blocked: bool }
pub struct ApplyErrPlan           { pub reservation: ReservationFacts }
pub struct ApplyHeldPlan          { pub reservation: ReservationFacts }
pub struct KvtAdvancePlan         { pub document: DocumentId, pub kvt1_raw: Vec<u8>,
                                    pub attempt_no: i64, pub observation: ConfirmObservation }
pub struct FinalizePlan           { pub document: DocumentId }
pub struct TerminalisePlan        { pub request: RequestId, pub event: AuditEvent,
                                    pub code: ErrorCode }
pub struct RefusalTerminalisePlan { pub request: RequestId, pub event: AuditEvent,
                                    pub code: ErrorCode }
    // Rev 14: NO `abort_dangling`. The live envelope sweeps a dangling `PREPARED`/`SIGNED` doc
    // of the same request unconditionally, by SQL predicate (`inline.rs:408-411`). A plan field
    // could only restate what the store will find; an adapter that OBEYED it would change
    // behaviour. What the sweep did comes back in `AppliedFacts::Terminalised.aborted`.
pub struct EscalatePlan           { pub fiscal_number: FiscalNumber, pub from: ShiftState,
                                    pub event: AuditEvent }
pub struct AuditPlan              { pub site: AuditSite, pub entity: AuditEntity,
                                    pub event: AuditEvent, pub severity: Severity,
                                    pub payload: AuditPayload, pub swallow_errors: bool }
```
The compiled skeleton carries a **reduced stand-in** of the subset it exercises — unit-like
payloads, `SendIntentFacts` without `expected_doc_state`, a one-field `HeldFacts` — not a
verbatim copy (rev 13 said "verbatim"; it was not). What the skeleton shares with this list is
the NAMES and the closed sets (`PlanKind`, `EmptyCommitKind`, `Phase`, the continuations). No type
is declared twice in this spec.

### 5.1.3 The `(phase, plan, outcome) → event / continuation` matrix — normative

**The key includes the PHASE** (round-9 fix): the same `(plan, outcome)` pair legitimately has
different continuations in different phases — `FinalizeAck + FinalizeStateConflict` is structural
drift at P10c (`inline.rs:1104`) but a **swallowed re-read** inside the Z-quiescence pass
(`z_builder.rs:136-139` ignores every `Ok` outcome). A triple absent from this matrix is an
`InvariantBreach`, never a silent skip; `decide_phase` and the executor both match exhaustively
over it (R6-11 + R6-17b). The skeleton's `matrix()` is the executable copy and its test
`matrix_is_exactly_the_spec_table` holds a third: **62 cells**, compared over all 17 × 25 × 25
triples.

**How every row was derived (rev 14).** From the arm that CONSUMES the stage's result in
`inline.rs` / `inline_map.rs`, not from the stage. Rev 13 read the stages; ten rows were wrong or
incomplete while every one of their citations was correct.

**The closed continuation set** (nine):

| continuation | meaning — and what it writes |
|---|---|
| `Advance` | the next phase |
| `TerminalSuccess` | the command returns success; no further commit |
| `TerminalRefusal` | the command returns the mapped error; no further commit **in the matrix** (a `RefusalTerminalise` that aborted a SHIFT-CLASS doc is followed by one best-effort escalation — see the `refusal` rows) |
| `ThenRefusalTerminalise` | a SECOND, mandatory commit follows: `apply(RefusalTerminalise)` with the event the row names. Its own crash boundary (A.3). The lane RUNS it — it is never handed back as a to-do |
| `AnswerInProgress` | success-shaped **`202 IN_PROGRESS`** and **no inbox write**: the row stays `PROCESSING`; boot, convergence or the operator own the rest (`inline.rs:955-978`). `document_state` is re-read from the ledger and defaults to `SENDING` |
| `ResolveAgainstLedger` | the command does NOT hold this inbox row (`Noop` / `NotNew`): read the ledger and answer from it — success, in-flight `202`, refusal, or `Internal`/500 when the ledger is empty (`inline.rs:213-224`). **No write**; the foreign lease is never touched |
| `ResolveReplay` | the same ledger read by a command that DOES hold the lease (`inline.rs:979-1016`, `:1113-1143`): `Ok` ⇒ that outcome, no write; a **terminal verdict** (`DpsRejected` / `SHIFT_MANUAL_RECON`, `:237-243`) ⇒ `RefusalTerminalise{INLINE_RESOLVE_TERMINAL}`; **unknown truth ⇒ no write**, the lease is left `PROCESSING` on purpose ("never a false REJECTED") |
| `StructuralDrift` | P10c only: `RefusalTerminalise{INLINE_ADVANCE_DRIFT}` over an ISSUED doc — the intentional audited divergence (`inline.rs:1092-1112`) |
| `SwallowedRetryRead` | PZ-1a only: the outcome is ignored and the pass re-reads |

| phase | plan | outcome | event | continuation |
|---|---|---|---|---|
| P0/P1 | `AcquireProceed` | `Applied(Acquired)` | `Acquired{doc,lnd}` | → P2 (`inline.rs:823-824`) |
| P0/P1 | `AcquireProceed` \| `AcquireResume` | `EmptyCommit(AcquireNoop)` | `IntakeNoop` | **`ResolveAgainstLedger`** — the arm first writes the best-effort Critical `INLINE_NOOP_UNEXPECTED` audit (`inline.rs:831`; an `Audit` plan with `swallow_errors`), then resolves (`:850`). Neither progress nor a refusal |
| P0/P1 | `AcquireResume` | `Applied(Resumed)` | `Resumed{doc}` | → P2 (no lnd, no mint) |
| P0/P1 | `AcquireReject` | `Applied(Terminalised)` | `RefusedInTx{reason}` | **`TerminalRefusal`** — self-contained: inbox `REJECTED` + audit ride in the stage's own tx; `inline.rs:852-856` maps only, no second commit |
| P1′ | `AcquireSnapshotReloadReject` | `Applied(Terminalised)` | `RefusedPreLease` | **`TerminalRefusal`** (winner arm, `stage_acquire.rs:179`) |
| P1′ | `AcquireSnapshotReloadReject` | `EmptyCommit(AcquireSnapshotRejectLoserNoop)` | `IntakeNoop` | **`ResolveAgainstLedger`** — the STAGE writes no audit for the loser (herd guard, `:191`), but the consumer's `Noop` arm audits EVERY `Noop`, the loser included (`inline.rs:825-850`): one `INLINE_NOOP_UNEXPECTED` per losing worker. Rev 13's "no audit" was true of the stage and false of the command |
| F-begin | `InboxSyntheticBeginInsert` | `Applied(BeginMinted)` | `BeginMinted` | → nested BEGIN ladder. Any nested result other than `OFFLINE_LOCAL_ACK` ⇒ the same 503 as the next row (`inline.rs:1754-1760`) |
| F-begin | `InboxSyntheticBeginInsert` | `Conflict` | `BeginReplayPending` | **`TerminalRefusal`** — fail-closed `503 OFFLINE_SESSION_BEGIN_PENDING` (`inline.rs:1705-1715`); no write, and the PARENT's inbox row stays `NEW` |
| P2 | `SignPinFresh` / `SignPinReentry` | `Applied(Pinned)` | `Pinned{…}` | → P3 |
| P2 | `SignPinFresh` / `SignPinReentry` | `EmptyCommit(SignPinRowMissing \| SignPinStateConflict \| SignPinD5GateBlocked \| SignPinSnapshotIdMismatch \| SignPinNodeStateMissing \| SignPinLost)` | `PinRefused{kind}` | **`ThenRefusalTerminalise`** `INLINE_SIGN_FAIL` — six live `PinResult` refusals (`stage_sign.rs:278/:282/:305/:321/:346/:389`), each an empty commit that reaches `inline.rs:861-867` as `Err(SignError)`. Without these arms every routine P2 refusal would classify as `InvariantBreach` ⇒ node STOP |
| P4 | `SignPersist` | `Applied(Signed)` | `Signed` | → P5/P6 by lane (`dispatch_post_sign`, §5.1.3a) |
| P4 | `SignPersist` | `EmptyCommit(SignPersistCasNotApplied)` | `SignPersistConflict` | **`ThenRefusalTerminalise`** `INLINE_SIGN_FAIL` — the tx commits EMPTY, the stage returns `Err` (`stage_sign.rs:593-596`) and `inline.rs:861-867` terminalises: two commit boundaries. The CAS is `PREPARED→SIGNED`, so a miss means the doc is NOT `PREPARED`; the terminalise's sweep aborts it only if it is `SIGNED` (rev 13: "ABORTS the dangling `PREPARED` doc") |
| P3-abort | `SignDefectAbort` | `Applied` \| `EmptyCommit(SignAbortTransitionNoop)` | `AbortedOnDefect` | **`ThenRefusalTerminalise`** `INLINE_SIGN_FAIL` — the first commit is BEST-EFFORT (`stage_sign.rs:537`); the original sign error continues to the mandatory terminalise whatever the outcome — including a store `Err` (§5.1.1a). The client sees `500 SIGN_INTERNAL` |
| P5 | `OfflineAckCommit` | `Applied(OfflineAcked)` | `OfflineAcked` | **`TerminalSuccess`** — `200`, doc `OFFLINE_LOCAL_ACK`. The inbox row is NOT written in-command: `mark_done_tx` has two callers (`stage_finalize.rs:307`, `inbox_reaper.rs:205`) and neither is on this lane, so the row rests `PROCESSING` for the reaper |
| P5 | `OfflineAckUnstampedAbort` | `Applied` | `OfflineAbort` | **`ThenRefusalTerminalise`** `INLINE_OFFLINE_REFUSED` (`inline.rs:898-905`; A.3 row 11). The stage already moved the doc to `ABORTED` |
| P5 | `OfflineAckRefused` | `Applied` | `OfflineRefused{reason}` | **`ThenRefusalTerminalise`** `INLINE_OFFLINE_REFUSED` — the stage committed only its `OFFLINE_ACK_REFUSED` audit; the doc is still `SIGNED`, so the terminalise's sweep aborts it |
| **P6 pre-commit** | `SendIntent` | `SendIntentCommitted(receipt)` | `Authorized{receipt}` | → coherence gate → P7 |
| **P6 pre-commit** | `SendIntent` | `EmptyCommit(SendStateConflict \| SendDocumentMissing)` | `SendReplay{kind}` | **`ResolveReplay`** — audit round 12, B1. `inline_map.rs:438-441` classifies both as `ResolveReplay` ("the send-stage analog of `Noop` — NOT a send failure"). This is also the R6-12 ER case: an `ERROR_RETRYABLE` doc reaching P6 gets no reservation and no wire, and answers `202` from the ledger |
| **P6 pre-commit** | `SendIntent` | `EmptyCommit(SendOfflineDocRoutedOnline \| SendSignedArtifactMissing \| SendEnvelopeBuildFailed)` | `SendRefused{kind}` | **`ThenRefusalTerminalise`** `INLINE_SEND_ERROR` — these three surface as `Err` from the stage (`stage_send.rs:1900-1907`) ⇒ `inline.rs:909-915` |
| P6 | `SendIntentSignerRefusedAudit` | `Applied(AuditWritten)` | `SignerRefused` | **`ThenRefusalTerminalise`** `INLINE_SEND_REJECT` (`inline.rs:951`). `inline_map.rs:442-444` routes it through the SAME `Reject` arm as a DPS reject; that arm's shift-class branch (`:940-946`) is not expected for this cause, because the signer guard bypasses `ShiftOpen`/`ShiftClose`/`ZReport` (`stage_send.rs:1678-1681`). The doc is `SIGNED`, so the sweep aborts it |
| **after `SendIntentCommitted`** | *(coherence gate — not an `ApplyOutcome`)* | receipt ↔ facts ↔ envelope mismatch | `SubmitRefused(sealed)` | **the marker is DURABLE ⇒ the command OWES the inbox terminalise**, exactly like a wire refusal: one `apply(RefusalTerminalise)` via `into_inbox_terminalise()`, zero wire calls (R6-15) |
| P7-R | `RefusalTerminalise` | `Applied(Terminalised)` | `WireRefusedTerminalised` | **`TerminalRefusal`**: mapped error; the reservation stays `CALL_STARTED` for boot (§3.4) |
| P8 | `Record` | `Applied(Recorded)` | `Recorded{axes}` | → P9. The node effect (STOP / BLOCKED) rides in THIS tx (`delivery_reservation.rs:755-779`), not in the apply |
| P8 | `Record` | `Conflict` | `AuthorityMismatch` | **`ThenRefusalTerminalise`** `INLINE_SEND_ERROR` — the full-authority CAS miss is `RecordError::AuthorityMismatch`, a documented HARD error (`delivery_reservation.rs:625-629`, `:716-718`). The record envelope ROLLS BACK (trace completion and audit included); the doc rests `SENDING`, the reservation `CALL_STARTED`. The wire HAS fired: this is a `REJECTED` inbox beside a possibly-issued doc, which boot resolves. Not a benign drop |
| P9 | `ApplyAcceptedOnlineIssuance` | `Applied(AppliedOutcome)` | `AppliedOutcome{facts}` | → P10a (§5.1.3a) |
| P9 | `ApplyRejectedPreSent` | `Applied(AppliedOutcome)` | `AppliedOutcome{facts}` | **`ThenRefusalTerminalise`** — a SHIFT-CLASS doc: `EscalateShiftToManualRecon` first, then `INLINE_Z_SHIFT_REJECT` with the manual-recon code (`inline.rs:940-946`); any other doc: `INLINE_SEND_REJECT` (`:951`) |
| P9 | `ApplyErrorRetryable` | `Applied(AppliedOutcome)` | `AppliedOutcome{facts}` | **`AnswerInProgress`** — audit round 12, B2. `inline_map.rs:432`: `ErrorRetryable ⇒ InProgress`. The doc IS `ERROR_RETRYABLE` (−13/−14); no terminalise, no escalation |
| P9 | **`ApplyHeldTransient`** | `Held(facts)` | `HeldForOperator` | **`AnswerInProgress`** — the DOMINANT live apply family (every `SubmittedUnknown` leaf ⇒ `HeldNotAutoRelease`, `delivery_reservation.rs:1002`). The apply tx ROLLS BACK and `stage_send.rs:1997-1998` swallows exactly that error; the record-time decision is `Routed{ErrorRetryable}` ⇒ `InProgress`. The doc rests `SENDING`, the reservation `PENDING_APPLY`, the node STOP (written by `Record`) |
| P9 | *(each of the four `Apply*`)* | `EmptyCommit(ApplyStaleGeneration)` | `StaleApplyNoop` | **the same continuation as that plan's row above** (`Advance` / `ThenRefusalTerminalise` / `AnswerInProgress` / `AnswerInProgress`). The consumer never inspects `applied`: `stage_send.rs:1992-1993` is `Ok(_) => {}` and the returned outcome is built from the RECORD-TIME decision (`:2004-2008`). Rev 13 called this "terminal, benign"; nothing in the live path makes it terminal |
| P10b | `KvtAdvanceFromSent` | `Applied(KvtReached)` | `Kvt2Reached` | → P10c. One function runs both (`advance_to_ack`); a CAS miss in the KVT envelope is an `Err`, i.e. a store failure (§5.1.1a) |
| P10c | `FinalizeAck` | `Applied(Acked)` | `Acked` | **`TerminalSuccess`** |
| P10c | `FinalizeAck` | `EmptyCommit(FinalizeAlreadyAcked)` | `AlreadyAcked` | **`TerminalSuccess`** (idempotent) |
| P10c | `FinalizeAck` | `EmptyCommit(FinalizeStateConflict \| FinalizeDocumentMissing)` | `FinalizeDrift` | **`StructuralDrift`** — `kvt2_advance.rs:235-255` ⇒ `inline.rs:1092-1112`. The doc is ISSUED and stays `SENT`/`KVT2`; the inbox goes `REJECTED`, the client gets 500 |
| **PZ-1a** | `FinalizeAck` | `Applied(Acked)` | `StragglerAcked` | → next straggler (the pass stops at the first non-`KVT2` doc, `z_builder.rs:128-139`) |
| **PZ-1a** | `FinalizeAck` | `EmptyCommit(FinalizeAlreadyAcked \| FinalizeStateConflict \| FinalizeDocumentMissing)` | `StragglerNoop` | **`SwallowedRetryRead`** — every `Ok` outcome is ignored and pass 2 re-reads (`z_builder.rs:136-152`) — the phase-key's proof. An `Err` is NOT swallowed (§5.1.1a) |
| refusal | `PreAcquireTerminalise` | `Applied(Terminalised)` | `Terminalised` | **`TerminalRefusal`**: mapped error |
| refusal | `PreAcquireTerminalise` | `EmptyCommit(PreAcquireNotNew)` | `NotNew` | **`ResolveAgainstLedger`** — all nine live `NotNew` sites (`inline.rs:688/710/819/1801/1818/1877/1894/1916/1936`) call `resolve_against_ledger`, which can legally answer **200** |
| refusal | `RefusalTerminalise` | `Applied(Terminalised)` | `Terminalised` | **`TerminalRefusal`**: mapped error. The envelope also sweeps a dangling `PREPARED`/`SIGNED` doc of the request to `ABORTED` (+ `INLINE_REFUSED_DOC_ABORTED`), reported in `Terminalised.aborted`. **If that doc was SHIFT-CLASS, a third, best-effort commit follows outside the envelope**: `EscalateShiftToManualRecon` for an orphaned pending-drain shift (`inline.rs:488-490` → `:506-552`; its `Err` is swallowed, A.4 item 7). The matrix cannot key on facts, so this tail is stated here and bounded in A.3 |
| escalation | `EscalateShiftToManualRecon` | `Applied(Escalated)` | `Escalated` | **`ThenRefusalTerminalise`** — continue to the terminalise that follows. There is no `Conflict` row: "already RMR" is a pre-read short-circuit that issues NO plan (`backlog_drain.rs:2467-2470`); a non-escalatable shift is the `Audit{EscalateNoShift}` plan (`:2493`); a non-`Applied` CAS is an `Err` (§5.1.1a). All three still reach the terminalise |
| any | `Audit` | `Applied(AuditWritten)` | `AuditWritten` | continuation unchanged. "An audit never gates progress" is FALSE in general — `dispatch.rs:226` and `backlog_drain.rs:2493` **propagate** their error (A.4). A failed write is a store `Err`, not an `ApplyOutcome`: §5.1.1a. Only the `swallow_errors: true` sites (A.4 rows 1-5) leave the continuation untouched on failure |
| any | *(any)* | `InvariantBreach` | `Breach{which}` | STOP/RMR; never a retry loop (§5.4). Not a matrix cell: `resolve()` refuses it before the matrix is consulted |

**`Conflict` appears in exactly two rows** (F-begin, P8). Everything else that looks like a
conflict in the live code is an `EmptyCommit` kind or a store `Err` — §5.4.

### 5.1.3a Port results that select the next plan — NOT `ApplyOutcome`

The matrix covers the store. Three non-store results also choose a continuation; rev 13 had no
row for the third.

| phase | port result | live arms | note |
|---|---|---|---|
| after P4 | `dispatch_post_sign` (re-reads the node mode, `inline.rs:870-886`) | `Offline` ⇒ P5 · `Online` ⇒ P6 · `Refused` ⇒ `Audit{DispatchRefused}` (`dispatch.rs:226`) then `RefusalTerminalise{INLINE_DISPATCH_REFUSED}` · read `Err` ⇒ `RefusalTerminalise{INLINE_DISPATCH_ERROR}` | a reducer decision (§4.2); both terminalises trip the dangling-doc sweep (A.1 row 36 †) |
| P7 | `submit_authorized` ⇒ `Err(SubmitRefusedEvent)` | `inline.rs:909-915` | the P7-R row |
| **P10a** | `online_confirm` (lastChk, `inline.rs:1022`) | `Acked(kvt1)` ⇒ P10b · **`Hold`** ⇒ `AnswerInProgress` with `document_state = SENT` and the DPS id, no write (`:1146-1157`) · **`Drift`** ⇒ `RefusalTerminalise{INLINE_CONFIRM_DRIFT}` (`:1158-1169`) | `Hold` is the ordinary exit when lastChk has no KVT1 yet |

**R6-14 (drift gate):** CS-4a re-runs the Appendix-A scan in CI over BOTH idioms
(`with_immediate` envelopes AND pool-bound writes); any durable site inside the §2.5 boundary not
mapped to a variant — or not listed in A.1.b/A.2 as excluded/read-only, or in the shell list —
fails the gate. Adding one is a spec amendment.

### 5.2 `RecordPlanV1` — the reducer computes the policy (blocker 4)

The live record envelope receives already-classified values (`stage_send.rs:1166` doc: it
commits `record_outcome` + `transport_trace` completion + the outcome audit, and its arguments
are built by the caller's `classify` step). Since **`prro-domain` already owns that vocabulary**
(§1.3), the reducer computes them with no type moves and no re-implementation:

`RecordPlanV1` is declared once, in §5.1.2 — its `authority` field is the sealed
`AttemptObservationFacts` (§6.1), and `outcome` / `discriminant` / `node_effect` are the
**domain** values the reducer computes (`prro-domain::delivery`), never re-derived by the store.

The store adapter makes **no classification decision**; it binds and commits. R6-3 pins that the
adapter derives nothing (a static scan: the record adapter must not call `classify` /
`ObservedOutcomeV1::record` / `EvidenceDiscriminant::from_evidence`).

### 5.3 V2 target (CS-5+/CS-7, NOT CS-4): `TransitionPlan { preconditions, writes:
Vec<PlannedWrite>, audit }` — envelope variants become typed write-lists one family at a time;
the ledger-never-changes-without-its-forensic-row rule binds V2 as the in-envelope audits bind V1.

### 5.4 Conflict taxonomy — what CS-4 actually has

Rev 13 described a pre-side-effect "reload → re-decide → retry once" rule and mapped
`Conflict → RecomputeOnce` at P1, P2 and P6. **The live fiscalize path has no recompute and no
typed pre-marker conflict**: `stage_send::run` is one call to `run_one_attempt`
(`stage_send.rs:1458-1470`); a doc-state mismatch is `EmptyCommit(SendStateConflict)`; an SQL
`RAISE(ABORT)` — the fence trigger included — is a store `Err`. In CS-4 the stage guards remain
the in-tx authority (§4: "fail-loud backstops"), so every in-tx result already has a typed
outcome, a consumer arm and a row. Rev 14 removes the mechanism from CS-4 instead of specifying
a behaviour the live path does not have:

| what happens | where | representation | reaction |
|---|---|---|---|
| a typed stage refusal or replay | every stage | `EmptyCommit(kind)` | its §5.1.3 row |
| the F-begin inbox insert is a duplicate | F-begin | `Conflict` | `TerminalRefusal`, 503 |
| the full-authority record CAS misses | P8 | `Conflict` | `ThenRefusalTerminalise` — a HARD error |
| an apply for a superseded generation | P9 | `EmptyCommit(ApplyStaleGeneration)` | a no-op; the command continues on the record-time decision |
| an apply the routing holds | P9 | `Held` | `AnswerInProgress` |
| the transaction fails outright (DB fault, `RAISE(ABORT)`, a non-`Applied` CAS the stage bails on) | any | `StoreError` | §5.1.1a |
| a plan precondition the store proves false | any | `InvariantBreach` | STOP/RMR; never a loop |

Two absolutes are unchanged: **after `SendIntentCommitted` nothing is ever re-authorized or
re-sent** (spec #2 keystone — by construction: no continuation re-enters P6), and **nothing in
CS-4 retries an apply**. `Refuse` ≠ `Conflict` ≠ `InvariantBreach`; exhaustive `ApplyOutcome`
match, no wildcard (R6-11).

**Reserved for CS-5** (with backstop removal, per family): `Conflict → RecomputeOnce` at
P1/P1′/P2/P6-pre, bounded ≤1, then a typed `Refuse(ConcurrentStateChange)`. It becomes necessary
only when the reducer's out-of-tx decision REPLACES the in-tx guard, and it needs three things
this spec does not have: a named producer per phase, a zero-write guarantee for the conflicting
envelope, and a disposition for the second conflict. Operator decision 2026-12-05 (**OQ-5**,
§10): it is a CS-5 item and CS-4 must not implement it.

---

## 6. Crates and ports

`prro-engine`: deps `prro-domain` ONLY; executor-agnostic async; adapters live in `prro`.

### 6.1 The capability flow — #4B-literal, one write door, sealed authority values

```
// STEP 1 — the engine holds the envelope; the store gets FACTS, through the ONE write door:
pub struct SendIntentFacts {
    pub request: RequestId, pub document: DocumentId,
    pub envelope_hash: EnvelopeHash, pub binding: DpsProtocolBinding,
    pub expected_doc_state: DocStatePrecondition,     // Signed | OfflineLocalAck
}
// apply(SendIntent{facts}) -> ApplyOutcome::SendIntentCommitted(SendIntentReceipt)
//   The adapter runs the existing tx-D path, CONSUMES the CS-3 sealed Authorization internally
//   and converts it to the receipt; the token dies in the adapter. The envelope never crosses.
pub struct SendIntentReceipt {                        // identity-bearing, NO wire power
    pub reservation_id: ReservationId, pub document_id: DocumentId,
    pub request_id: RequestId,      // REQUIRED — `SendIntentFacts` was moved into the store, so
                                    // the sealed post-marker event can only build the inbox
                                    // terminalise if the receipt carries the request id
    pub attempt_no: i64,
    pub authorized_generation: i64, pub envelope_hash: EnvelopeHash,
    pub binding: DpsProtocolBinding,
}   // = the live AttemptObservation identity set (delivery_reservation.rs:407)

// STEP 2 — prro-engine::delivery. A PRIVATE module: the three sealed types are DEFINED in it
// and re-exported, so their fields are private to it. The executor and every sibling module can
// hold, move and consume them — never construct them. (Rev 13's skeleton declared them at the
// crate root, where private fields are visible to every descendant module; fabrication compiled.)
pub struct AuthorizedSubmission { receipt: SendIntentReceipt,
                                  envelope: BoundSignedEnvelope }               // non-Clone

async fn authorize_submission<S: StorePort>(store: &S, facts: SendIntentFacts,
                                            envelope: BoundSignedEnvelope)
    -> Result<AuthorizeOutcome, StoreError>
    //   AuthorizeOutcome = Authorized(AuthorizedSubmission)
    //                    | PreMarker(ApplyOutcome)                  // no marker; UNINTERPRETED —
    //                                                               // the executor's matrix decides
    //                    | PostMarkerIncoherent(SubmitRefusedEvent) // marker DURABLE
    // On SendIntentCommitted(receipt) the private ctor binds receipt + envelope AFTER the
    // coherence gate — FIVE comparisons:
    //   receipt.document_id == facts.document
    //   receipt.envelope_hash == facts.envelope_hash   envelope.hash == facts.envelope_hash
    //   receipt.binding == facts.binding               envelope.binding == facts.binding
    // A mismatch is a POST-MARKER REFUSAL, not an InvariantBreach: the marker is already
    // durable, so the command owes the inbox terminalise, exactly as a wire refusal does.
    // Zero wire, no capability constructed (R6-15).

async fn submit_authorized<D: RawDpsPort>(dps: &D, auth: AuthorizedSubmission)
    -> Result<AttemptObservationFacts, SubmitRefusedEvent>
    // Consumes the capability (move). THE single caller of RawDpsPort::submit. There is no
    // second "echo check": the capability cannot exist unless the gate above passed. The
    // adapter's own live-binding check runs inside submit(); its refusal ⇒
    // Err(SubmitRefusedEvent::AfterMarkerNoCall(UnobservedStartedFacts)).

// STEP 3 — sealed authority values (non-Clone, private fields, constructed only in `delivery`):
pub struct AttemptObservationFacts { /* receipt identity + observed wire evidence */ }
    // tx E's CAS consumes this — a Record without a wire is UNCONSTRUCTIBLE (R6-8).
pub struct UnobservedStartedFacts   { /* request + reservation id + cause; PRIVATE fields */ }
pub enum SubmitRefusedEvent {
    AfterMarkerNoCall(UnobservedStartedFacts),            // the wire refused
    AfterMarkerIncoherentReceipt(UnobservedStartedFacts), // the gate refused; the wire never ran
}
impl SubmitRefusedEvent {
    /// The ONE plan constructor: the command-level terminalise the live path performs
    /// (`inline.rs:913`).
    pub fn into_inbox_terminalise(self) -> TransitionPlanV1 { /* RefusalTerminalise{
        event: INLINE_SEND_ERROR, code: SEND_INTERNAL } — the doc is SENDING, which the
        envelope's sweep excludes (`:410`), so it is not aborted */ }
    pub fn reservation_id(&self) -> ReservationId;   // read-only, for audit/telemetry
    pub fn cause(&self) -> SubmitRefusalCause;       // read-only
    // There is deliberately NO constructor yielding reservation/node authority: the CS-5
    // NormalizeStartedWithoutObservation (§3.4) adds one, in its own semantic PR.
}

// The store adapter needs the CAS tuple — it gets it by CONSUMING the sealed value, so the
// same authority can never back two Records:
impl AttemptObservationFacts { pub fn into_cas_tuple(self) -> RecordCasTuple; }
```

**What the module boundary does and does not give.** A sibling module cannot BUILD a sealed
value; it can still CALL `authorize_submission` / `submit_authorized` with ports of its own
(they are crate-visible). The type system therefore proves "this authority came out of the
flow", not "the flow ran against the production ports" — that second half is R6-9's
single-wire-door scan.

Consume-once holds twice with no friend construct: engine (non-Clone moves) and store
(call-once SQL). The #4B-shaped `RawDpsPort` relocates to `prro-dps-contract` in CS-6 (a move,
not a redesign).

### 6.2 Anti-god-object budget

`prro-engine` ≤ **1500** non-test lines (CS-4); coordinator ≤ **400**; reducer family ≤ **400**;
**exactly 5 port traits**; ≤ **7 methods each**; ≤ **24 total** (current design: 2+2+1+3+n). One
committed `engine_budget.rs` enforces every cap. Bans (static-scan/purity): no SQL strings; no
sqlx/tonic/axum/tokio dep edges; **no `#[cfg(feature)]` in the engine** (the harness seam lives
in `prro`, §7.2); no port method returning a raw tx/connection. Growth only by spec amendment.

### 6.3 Why the engine stays small

Because `prro-domain` already carries the delivery/evidence vocabulary (§1.3), the engine adds
only: the command/phase types, the reducer family, the plan enum, the `delivery` capability
module, and the executor loop. It re-uses `classify` / `ObservedOutcomeV1` /
`EvidenceDiscriminant` / bindings / `NodeEffect` as-is — no duplication, no lockstep table.

---

## 7. CS-4 slices

**CS-4a** scaffolding: engine + gates + 5 ports + `delivery` module + reducer family + fakes +
the Appendix-A drift scan (R6-14) + the `EnvPort` re-seam (§7.2). **CS-4b** the harness
(RED-first). **CS-4c** the flip (+ fuzzer re-seam R6-7 + legacy door §8.1). **CS-4d** doc sync
(roadmap/CLAUDE.md + `stage_send.rs` ER headers + `inline.rs:1073/:1099`).
Rollback: CS-4c is one wiring commit; zero migrations, zero data implications.

### 7.2 Twin-DB + transcript deterministic harness

- Two isolated DBs from ONE frozen fixture; ONE frozen corpus (ingress fixtures + N fuzzer
  scripts; **N=256 PR / 4096 nightly**); scripted DPS only.
- **Deterministic signer:** BOTH paths run on the deterministic `SignPort` stub (the fuzzer's
  `det_signing_ctx` precedent) — live CMS signing reads real time internally, so CMS bytes are
  comparable only under the stub. The live signer keeps its existing non-differential coverage.
- **Clock/ID determinism — honest split (hardening 2):**
  (a) **In-process sites are re-seamed** through `EnvPort` in CS-4a: the three live `Utc::now()`
  sites the fiscalize path crosses (`inline.rs:1675` business_ts, `stage_sign.rs:601` now_iso,
  `stage_send.rs:1222`) and the two ID mints (`stage_acquire.rs:868` `DocumentId::new()`,
  `stage_send.rs:815` `Uuid::now_v7()` reservation id).
  (b) **DB-side stamps cannot be seamed without a migration** (SQLite `DEFAULT
  (CURRENT_TIMESTAMP)`; 31 column defaults in `001_baseline.sql` alone) and CS-4 is zero-migration →
  those columns are **normalized order-preservingly** in the dumps, and the normalization list
  is **derived from the schema AND from the repository SQL** — the round-7 correction: deriving
  only from `DEFAULT (CURRENT_TIMESTAMP)` misses every column stamped by an EXPLICIT
  `CURRENT_TIMESTAMP` in a statement, of which there are six on this path, each verified to have
  **zero** defaults and 1-5 explicit write sites: `ingress_inbox.processed_at`,
  `fiscal_documents.signing_inputs_pinned_at`, `fiscal_documents.submission_attempted_at`,
  `fiscal_documents.first_kvt1_at`, `offline_codes.consumed_at`, `transport_trace.completed_at`.
  The derivation therefore scans both idioms, with a pin that it is complete — so a new stamped
  column cannot silently escape comparison. (`RequestId::new()` at `handler.rs:558` is shell-scope
  under §2.5; the harness supplies request ids from the frozen fixture rather than seaming it.)
- **Shared hook seam:** `PhaseHook` calls live in the shared `prro` stage wrappers (both paths
  cross them), `feature = "test-support"`-gated, no-op unit in production. TWO boundary kinds:
  (i) after every tx commit, before the next side effect; (ii) after every external side effect
  (wire submit / probe / sign), before the next tx. Each hook emits a **phase label**.
- **Comparison** at every boundary: (a) normalized dumps of all 13 tables (`fiscal_documents`,
  `node_state`, `shifts`, `offline_sessions`, `delivery_reservation`, `audit_log`,
  `ingress_inbox`, `document_files` incl. XML + CMS bytes, `transport_trace`, `outbox`,
  `signing_config_snapshots`, `offline_codes`, `chain_seed_transitions`); (b) the wire/probe and
  sign **transcripts**; (c) the **phase-label sequence**; (d) the returned outcome — **compared
  on COMPLETED runs only**.
  **Column-level exclusions, grounded in A.1.a (not blanket):** `document_files.created_at` is
  destroyed on every re-drive (`replace_tx` is `INSERT OR REPLACE` and omits the column, whose
  `DEFAULT (CURRENT_TIMESTAMP)` then re-fires), so it differs purely by re-drive COUNT and is
  normalized, not compared; the `updated_at` columns the four A.1.a triggers stamp are likewise
  normalized. Every other column is compared. The exclusion list is closed and pinned — adding a
  column to it is a spec amendment, so "just normalize it away" cannot become the escape hatch
  for a real divergence.
- **Symmetric fault injection (round-8 hardening).** A.4's "compare, don't wildcard" rule is only
  checkable if both twins can be made to fail identically. The harness therefore carries a
  test-only injector, `feature = "test-support"`, keyed by **`(AuditSite, ordinal)`** for the
  autocommit-audit half and by a **SQLite failure trigger** (a temporary `RAISE(ABORT)` on the
  targeted table, installed and dropped by the harness) for the store half. One schedule object
  drives BOTH databases, so a swallowed write failure is reproduced on both sides and its
  absence is compared, not excused. Default schedule = no faults; the injected schedules are
  their own fixture class.
- **R6-10:** the NEW path ×2 ⇒ identical dumps AND transcripts AND label sequences.

### 7.3 Boot note: `BootReconcile` stays a CS-5 slice honoring reservation-pass-before-per-FN-loop
(canary exists) and the whole-App recon scope; "one command per FN issued by a boot driver".

---

## 8. Legacy path and non-goals

### 8.1 After CS-4c the legacy direct path has NO production door. **Both** live callers go
through the coordinator, each carrying its own FN lease (§2.5): the ingress binding
(`inline_binding.rs:124`) and **auto-Z** (`app.rs:915` → `auto_z.rs:268`, which calls
`inline::run` directly today). The fuzzer interp drives the SAME seam. The legacy entry is
`test-support`-gated (retires with the harness after CS-5's drain family). Static gate: the only
non-test-support caller of `inline::run` is the coordinator adapter — a scan that must count
**two** production callers of the coordinator and **zero** of `inline::run`.

### 8.2 Non-goals: no axes-split (CS-5) · no family migrations (CS-5) · no store extract / V2
(CS-7) · no mailbox (CS-5) · **zero migrations** — which is also why no new evidence-cause
variant may be introduced (§1.3: the values are trigger-enforced) · no contract-crate population
(CS-6, incl. relocating `RawDpsPort`) · **no P7-R in-process normalization** (§3.4, CS-5) · no
B11 (CS-8).

---

## 9. RED-pins and teeth

- **R6-1** budget caps (+canaries: oversized file / 8th method / 6th trait).
- **R6-2** purity gate (+sqlx dev-dep canary).
- **R6-3** reducer totality + backstop coincidence + `(disposition, effects)` pairing (None ⟺
  StaysNew) + **adapter-derives-nothing** scan (§5.2).
- **R6-4** twin-DB + transcript + label-sequence equivalence at every boundary; canary:
  fence-skipping adapter REDs at P6.
- **R6-5** W6 pins stay green UNCHANGED. **R6-6** single apply door.
- **R6-7** fuzzer re-seam in the flip PR; interp entry == production entry.
- **R6-8** sealed-value trybuild: `AuthorizedSubmission`, `AttemptObservationFacts`,
  `UnobservedStartedFacts` — fabricate / clone / use-after-move each fail to compile.
  **Fabrication is tested from a SIBLING MODULE of `delivery`**, not only from another crate:
  that is the case rev 13 failed (probes S01-S06 in the measure script are the artifact form).
- **R6-9** single wire-door scan + zero-I/O refusal canaries + **P7-R canary (round-7
  corrected)**: a post-marker refusal terminalises the INBOX (`REJECTED` + `INLINE_SEND_ERROR`
  audit) while leaving the doc `SENDING`, the reservation `CALL_STARTED` and the node untouched.
  Both halves are pinned: removing the terminalise REDs, and adding an in-process reservation
  normalization (§3.4's CS-5 item) REDs too.
- **R6-10** harness self-determinism (dumps + transcripts + labels).
- **R6-11** exhaustive `ApplyOutcome`; **no apply is ever retried in CS-4** (+canary: a pre-marker
  `Conflict` is `Unmapped`, never a retry — `an_unmapped_triple_is_refused_not_advanced`).
- **R6-12** ER never reauthorizes (+widen-allowlist canary).
- **R6-13** unrouted ⇒ `Defer(NotRoutedUntilCs5)` (+static scan, +property).
- **R6-14** the Appendix-A drift gate — defined in §5.1.3.
- **R6-15** the coherence gate (§6.1): a receipt naming another document, hash or binding, or an
  envelope that is not the authorized one, ⇒ **zero** wire calls and exactly one
  `RefusalTerminalise{INLINE_SEND_ERROR}` in phase P7-R. Five comparisons, five canaries (remove
  any one ⇒ RED) — `incoherent_authorization_refuses_before_any_wire_call`.
- **R6-16** boundary + lease: static scan — `prro-engine` and the coordinator adapter contain
  **zero** `acquire_fn_gate` calls, and the engine names **no tokio type** (purity gate covers
  the dep; a scan covers the symbol); a directed **deadlock canary** — drive the coordinator from
  a caller that already holds the FN lease (the auto-Z shape, `app.rs:915`), a self-acquiring
  executor hangs and the 5 s bound REDs it; and a **wrong-FN canary** — pass FN-B's
  `FnLeaseProof` for an FN-A command ⇒ refusal, zero writes, in BOTH public lanes (skeleton
  test `wrong_fn_lease_is_a_typed_refusal_with_zero_writes_in_both_lanes`).
- **R6-17 (rev 14: measured)** the contract compiles AND is exercised.
  `docs/superpowers/specs/2026-08-27-spec6-port-skeleton.rs` builds with zero warnings and passes
  **16** tests under `rustc --edition 2021 --test` on the pinned 1.95.0 (zero dependencies,
  `#![forbid(unsafe_code)]`), in debug and with `-O`. **Nothing runs it in CI today** — wiring the
  artifact and its measure script into CI is a CS-4a deliverable (§10). The tests, by what they
  pin:
  - the send lane, driven by a SCRIPTABLE fake store —
    `happy_path_consumes_the_capability_and_the_cas_tuple` (one wire call, the authority consumed
    once, tx D then tx E); `p7r_wire_refusal_owes_exactly_the_inbox_terminalise`;
    `incoherent_authorization_refuses_before_any_wire_call` (R6-15);
    `pre_marker_refusal_runs_the_mandatory_terminalise`;
    `pre_marker_replay_kinds_are_not_refusals` (B1); `p8_authority_mismatch_terminalises_in_lane`;
    `a_breach_stops_the_lane_at_every_apply`; `an_unmapped_triple_is_refused_not_advanced`;
    `a_store_failure_follows_its_disposition`;
  - the q5u lane — `best_effort_abort_always_reaches_the_mandatory_terminalise` (the abort
    commits, commits empty, or FAILS: the terminalise runs every time);
  - both lanes — `wrong_fn_lease_is_a_typed_refusal_with_zero_writes_in_both_lanes` (R6-16);
  - the tables — `matrix_is_exactly_the_spec_table`, `every_closed_variant_is_used_by_the_matrix`,
    `the_same_plan_differs_by_phase`, `store_err_disposition_is_exactly_the_spec_table`;
  - `production_shaped_future_is_send` — both lane futures, against ports whose normative form
    is `trait …: Sync` with `+ Send` futures (the single-threaded fakes cannot show this).
- **R6-17b (rev 14) — exhaustiveness and teeth, as MEASURED.** `PlanKind`, `Phase`,
  `EmptyCommitKind`, `Continuation`, `OutcomeTag` and `StoreErrDisposition` are declared through
  one macro that also generates `ALL`, so no test carries a hand-written variant list (rev 13's
  did; `ApplyHeldTransient` was missing from it, and its only cell could be deleted unnoticed).
  `matrix()` and `store_err_disposition()` match `PlanKind` with no wildcard, so a new plan fails
  to compile in both. The inner `(phase, outcome)` matches end in `_ => None`, which is correct —
  "illegal here" IS `None`; that the mapped set is exactly the table is a TEST, not a compile
  guarantee.
  `2026-08-27-spec6-port-skeleton.measure.py` (committed next to the artifact; `python3 <path>`,
  needs only `rustc`) mutates scratch copies and prints:

  | pass | mutants | killed | killed by lane behaviour alone † |
  |---|---|---|---|
  | delete a matrix cell | 62 | 62 | 11 |
  | swap a cell's continuation | 62 | 62 | 11 |
  | swap a store-`Err` disposition | 12 | 12 | 2 |
  | executor: lanes, `resolve`, coherence gate, literals | 31 | 31 | 31 |

  † the same run with the four double-entry tests skipped. The gap is real and stated: **51 of
  the 62 cells are pinned only by a second copy of the table**, because the skeleton implements
  two lanes (P6-P8 and the q5u abort). Their behavioural pin is CS-4b's twin-DB harness, not
  this artifact.
  Compile-fail probes (same script), each beside a positive control that compiles: fabricating
  `AttemptObservationFacts`, `AuthorizedSubmission` or a `SubmitRefusedEvent` from a sibling
  module (E0451); reading a sealed field (E0616); cloning either sealed value (E0599); consuming
  the authority twice (E0382); `mint; drop(guard); use` (E0505).
  For comparison — rev 13 as measured by audit round 12: 26 of 44 cells deletable, 13 of 21
  executor mutations surviving, fabrication compiling.

**Honest scope of the artifact** (so it is not over-read): it proves the SHAPE and the
capability/lease/matrix DISCIPLINE. It does not prove the real adapters, the SQL, or the crash
boundaries — those are Appendix A's inventory and §7.2's twin-DB harness, and cross-crate
unforgeability of the lease is not expressible in Rust at all (§2.5 says so rather than
pretending otherwise).

---

## 10. Status

**Audit round 12** (2026-12-04, `2026-12-04-spec6-audit-round-12.md`): NOT ready to LOCK — 3
blockers, 3 majors. **Rev 14 is the response**, plus the row re-derivation that round asked for;
the report's addendum lists every row's verdict and where each finding was fixed.

**OQ-5 — RESOLVED (operator decision, 2026-12-05): `Conflict → RecomputeOnce` moves to CS-5.**
Rev 14 removed it from CS-4 (§5.4) rather than specifying it; the alternative was to keep it
and add what it lacks. The reasons the removal was recommended, and now stands: CS-4 is
behaviour-neutral, the live path has no recompute, and while the stage guards still decide in-tx
there is nothing for a recompute to correct. Binding consequences:
- CS-4 implements **no** recompute and **no** apply retry (R6-11); a pre-marker `Conflict`
  outside the two rows of §5.1.3 is `Unmapped`.
- CS-5 owns it, together with backstop removal, and must specify per phase: the named producer,
  the zero-write guarantee for the conflicting envelope, the disposition of the second conflict,
  and a harness that reaches it. Recorded in the roadmap's CS-5 section.

OQ-1..5 are all resolved.

**Remaining pre-LOCK steps:**
1. An audit round independent of the authoring model lineage. Round 12 and this revision's
   re-derivation were not; they are decorrelated by method only.
2. Two things the re-derivation did not cover: the reducer's refusal table §4.2 against the
   pre-mint gates (`inline.rs:769/:778`) and `BuildReject` (`:695-712`), and the §7.2 harness
   design.

---

## Appendix A — Normative mutation inventory of the fiscalize path

**Scope.** Everything durably reachable from the ingress command path: `runtime/ingress/handler.rs::handle_command` → `services/write_path/inline.rs::run` (plus the second entry point `services/write_path/auto_z.rs::run_auto_z_if_over_limit` → `inline::run`). Paths reached only from boot recovery, the backlog drain, `online_convergence`, `operator_completion` or `admin` are **out of scope** and are listed under A.1.b.

**Path convention.** All paths are relative to `rust/prro/src/` unless prefixed `migrations/`.

**Granularity convention.** One table row = **one commit boundary** (a `with_immediate` envelope, or a pool-bound autocommit statement). Every inner durable statement inside an envelope is named with its own `file:line` in the *mutates* column. This is deliberate: the `TransitionPlanV1` unit is the envelope, because that is what commits or does not commit atomically. Where one envelope has outcome branches whose **write sets differ**, each branch gets its own row and its own variant.

**Phase order used for sorting:** `intake` → `z-quiescence` → `intake/acquire` → `sign-pin` → `sign-persist` → `abort` → `post-sign dispatch` → `offline-ack` → `send-intent` → `record` → `apply/confirm` → `kvt-advance` → `finalize` → `refusal/terminalise` → `escalation`.

---

### A.1 Durable mutation sites reachable from the fiscalize path

> **Round-7 reclassification (read this before using the table).** The table below predates the
> §2.5 coordinator boundary and is kept verbatim as evidence. Two adjustments bind:
> - **Rows 1-5 are SHELL EFFECTS, not `TransitionPlanV1` variants** — `handler.rs:642` intake
>   insert, `:673` / `:715` seam audits, `:741` release delete (whose own audits `:749`/`:776`
>   this table omits), and `auto_z.rs:240`'s synthetic Z inbox mint (with `auto_z.rs:146`'s
>   quiescence audit, row 8). They happen outside the coordinator; the harness still reproduces
>   them, as the shell's obligation. **Row 6 (`inline.rs:1700`, the B10 lazy-BEGIN mint) stays
>   INSIDE** — `inline` mints it itself.
> - **Row 29 `ApplyNotSubmitted` is UNREACHABLE** from fiscalize and moves to the reserved set:
>   `stage_send.rs:829-830` states it outright — "a `NotSubmitted` certainty (a pre-wire refusal)
>   never reaches record". Likewise row 4's `InboxNewReleaseDelete` exists only for
>   `FiscalError::NotImplemented`, which the production `InlineWritePath` does not produce.
>
> The authoritative type is **§5.1**; A.5 below is its evidence trail, not a second declaration.


| # | file:line | phase | kind | mutates | proposed `TransitionPlanV1` variant |
|---|---|---|---|---|---|
| 1 | `runtime/ingress/handler.rs:642` | intake | tx (own boundary — `ingress_inbox.rs:124`, opened *inside* a pool-bound fn) | `ingress_inbox` INSERT `status='NEW'` (`db/repositories/ingress_inbox.rs:122`). Replay/Conflict branch (`:127`) writes nothing. | `InboxIntakeInsert` |
| 2 | `runtime/ingress/handler.rs:673` | intake | **autocommit** | `audit_log` +1 `SEAM_OK_WITH_FAILURE_STATE` (`db/repositories/audit_log.rs:39`). `let _ =` best-effort. | `AuditSeamOkWithFailureState` |
| 3 | `runtime/ingress/handler.rs:715` | intake | **autocommit** | `audit_log` +1 `SEAM_REQUEST_ID_MISMATCH` (`audit_log.rs:39`). `let _ =` best-effort. | `AuditSeamRequestIdMismatch` |
| 4 | `runtime/ingress/handler.rs:741` | intake (post-fiscalize release, `NotImplemented` only) | **autocommit** | `ingress_inbox` DELETE `WHERE request_id=? AND status='NEW'` (`db/repositories/ingress_inbox.rs:111`) — row disappears; PROCESSING/DONE/REJECTED are unreachable by the guard. | `InboxNewReleaseDelete` |
| 5 | `services/write_path/auto_z.rs:240` | intake (auto-Z mints its own intake row) | tx (own boundary, `ingress_inbox.rs:124`) | `ingress_inbox` INSERT `status='NEW'`, deterministic key `autoz-<fn>-<shift_hex>`, `operation_type='Z_REPORT'`. Conflict writes nothing (`AUTO_Z_INBOX_CONFLICT`). | `InboxSyntheticZInsert` |
| 6 | `services/write_path/inline.rs:1700` | intake (B10 lazy-BEGIN mint) | tx (own boundary, `ingress_inbox.rs:124`) | `ingress_inbox` INSERT `status='NEW'`, `request_id=sha256("b10-begin-<fn>")[..16]`, `operation_type=OFFLINE_SESSION_BEGIN`, protocol `Internal`. | `InboxSyntheticBeginInsert` |
| 7 | `runtime/ingress/z_builder.rs:136` | z-quiescence (entry: `inline.rs:1827` live Z, `auto_z.rs:132` auto-Z tick) | tx × **N** (pool-bound `stage_finalize::run`, one own boundary per doc) | Per straggler doc in the *leading contiguous* `KVT2` run (`z_builder.rs:128-131`, `ORDER BY lnd` — MAC-chain load-bearing): the full `stage_finalize.rs:249` write set (row 34). N separate commits, **not one plan**. | `FinalizeAck` × N (one plan per doc; N boundaries) |
| 8 | `services/write_path/auto_z.rs:146` | z-quiescence (`QuiescenceOutcome::Pending`, auto-Z tick) | **autocommit** | `audit_log` +1 `AUTO_Z_QUIESCENCE_PENDING`, Warning, payload `{blocking:[{document_id,state}…]}`. `let _ =`. Tick then returns `NotDue` (`auto_z.rs:163`) with **no inbox row minted**. | `AuditAutoZQuiescencePending` |
| 9 | `services/write_path/inline.rs:1858` | z-quiescence (`QuiescenceOutcome::Pending`, live Z dispatch) | **autocommit** | `audit_log` +1 `INLINE_Z_QUIESCENCE_PENDING`, Warning, entity `ingress_inbox`. `let _ =`. Commits **before** the terminalise at `:1868`. | `AuditZQuiescencePending` |
| 10 | `services/write_path/stage_acquire.rs:145` | intake/acquire (pre-lease snapshot-reload failure) | tx (own boundary) | `ingress_inbox` `NEW→REJECTED` guarded CAS (`:149` → `ingress_inbox.rs:386`) + (winner only) `audit_log` `c-acquire-snapshot-reload-failed`, Critical (`:163`). Mutually exclusive with row 11-13 (both arms `return` at `:179`/`:191`). | `AcquireSnapshotReloadReject` |
| 11 | `services/write_path/stage_acquire.rs:215` (Proceed) | intake/acquire | tx (own boundary) | `ingress_inbox` `NEW→PROCESSING` (`:222`) + `signing_config_snapshots` INSERT-OR-IGNORE + SELECT id (`:850` → `signing_config_snapshots.rs:125`) + `node_state.next_lnd += 1 RETURNING` (`:856` → `node_state.rs:391`) + shift edge, one of: `shifts` INSERT CREATED + `node_state.current_shift_id/shift_state` CAS (`:906` ONLINE / `:973` OFFLINE → `shift/transition.rs:189`, incl. `shifts.rs:175`) and `shifts.state` CAS + `node_state.shift_state` mirror (`:909` C→Opening, `:976` C→OLPD, `:935` Opened→Closing, `:1017` Opened\|OLPD→CLPD → `shift/transition.rs:59`, incl. `shifts.rs:350` + `transition.rs:133`) + `fiscal_documents` INSERT `state='PREPARED'` (`:1065` → `fiscal_documents.rs:1951`) + `audit_log` `doc_prepared` (`:1077`). | `AcquireProceed { shift_edge, doc_mint }` |
| 12 | `services/write_path/stage_acquire.rs:215` (Resumed) | intake/acquire | tx (own boundary) | `ingress_inbox` `NEW→PROCESSING` (`:222`) + `audit_log` `resume_detected`, Info (`:490`). **No** lnd advance, **no** doc mint, **no** snapshot INSERT, **no** shift edge. | `AcquireResume` |
| 13 | `services/write_path/stage_acquire.rs:215` (Rejected) | intake/acquire → refusal | tx (own boundary) | `ingress_inbox` `NEW→PROCESSING` (`:222`) then **unguarded** `→REJECTED` (`:1234` → `ingress_inbox.rs:358`) + `audit_log` refusal row (`:1247`), `event_type` from `spec_event_for` (`:1186`), which **overrides** the caller's legacy string for 13 reasons. 16 callsites: `:262 :275 :313 :329 :345 :361 :383 :398 :441 :458 :584 :614 :655 :673 :716 :820`. Net externally visible diff `NEW→REJECTED`; **no lnd, no doc row**. | `AcquireReject { reason, event, severity }` |
| 14 | `services/write_path/stage_sign.rs:273` (fresh pin) | sign-pin | tx (own boundary — the 3-PRE envelope) | `node_state.next_z_report_number += 1 RETURNING` (`:352` → `node_state.rs:419`, Z artifacts only) + `fiscal_documents` pin: `previous_hash`, `z_report_number`, `signing_config_snapshot_id=COALESCE(…)`, `signing_inputs_pinned_at` (`:364` → `fiscal_documents.rs:2056`) + `audit_log` `sign_inputs_pinned`, Info (`:399`) + (offline lane, `:416`) `offline_codes` acquire CAS `RETURNING code_lnd, consumed_at, dps_code` (`:1121` → `offline_sessions.rs:389`) and `fiscal_documents` offline issuance stamp `offline_fiscal_no/date/session_id/dps_code` under `state='PREPARED' AND offline_dps_code IS NULL` (`:1128` → `fiscal_documents.rs:490`). | `SignPinFresh { z_alloc: bool, offline_stamp: bool }` |
| 15 | `services/write_path/stage_sign.rs:273` (re-entry: `:330` reuse branch, `:379` lost-pin-race branch) | sign-pin | tx (own boundary) | Usually a **read-back** of the existing stamp — but **not guaranteed read-only**: a doc pinned online-shaped (`offline_dps_code IS NULL`) that re-enters with mode ∈ {Offline, GoingOffline} + an OPEN session **will** consume `offline_codes` (`:1121`) and stamp `fiscal_documents` (`:1128`). No Z re-allocation, no second `sign_inputs_pinned` audit. | `SignPinReentry { offline_stamp: bool }` |
| 16 | `services/write_path/stage_sign.rs:549` | sign-persist | tx (own boundary — the 3-PERSIST envelope) | `fiscal_documents` CAS `PREPARED→SIGNED` (`:556` → `fiscal_documents.rs:326`) + `document_files` INSERT `PAYLOAD_XML` (`:561` → `document_files.rs:52`, plain INSERT, not upsert) + `document_files` INSERT `SIGNED_XML` (`:568`) + `fiscal_documents.unsigned_xml_sha256` **unguarded** UPDATE (`:571` → `fiscal_documents.rs:2111`) + `audit_log` `doc_signed`, Info (`:573`). Non-Applied CAS ⇒ early return at `:558`, envelope commits empty. | `SignPersist` |
| 17 | `services/write_path/stage_sign.rs:833` (entry `:537`) | abort (q5u deterministic tax defect) | tx (own boundary — third sign envelope) | `fiscal_documents` CAS `PREPARED→ABORTED` (`:836`) + `audit_log` `SIGN_DETERMINISTIC_DEFECT_ABORTED`, Warning, `entity_id = hex_lower` (`:840`). Fires **only** for `SignError::TaxSummary`. Does **not** release the Z number or the offline code consumed at `:352`/`:1121`. | `SignDeterministicDefectAbort` |
| 18 | `services/write_path/dispatch.rs:226` | post-sign dispatch (refusal) | **autocommit** | `audit_log` +1 `WRITE_PATH_DISPATCH_REFUSED`, Warning, entity `fiscal_document`/hex, payload `{document_id, fiscal_number, observed_mode, reason}` (`audit_log.rs:39`). 5 callsites: `:139` (node_state row missing), `:163` BLOCKED, `:173` STOP_MODE, `:183` CRYPTO_DEGRADED, `:193` GOING_ONLINE. Doc stays SIGNED, inbox stays PROCESSING. Error **is** propagated (`?` at `:235`) — the "fire-and-forget" comment at `:208-211` is stale. | `AuditDispatchRefused` |
| 19 | `services/write_path/stage_offline_ack.rs:196` (happy) | offline-ack | tx (own boundary) | `fiscal_documents` CAS `SIGNED→OFFLINE_LOCAL_ACK` (`:454` → `fiscal_documents.rs:676`; stamp columns already written at sign) + `node_state.last_known_unsigned_xml_sha256 := doc.unsigned_xml_sha256` (`:504` → `node_state.rs:164`) + `audit_log` `OFFLINE_LOCAL_ACK_APPLIED`, Info (`:521`). Guarded by the seed-equality `ensure!` at `:484`. **This is the offline-issuance chain-seed mover** (not one of the three CLAUDE.md-named movers; writes **no** `chain_seed_transitions` witness). | `OfflineAckCommit` |
| 20 | `services/write_path/stage_offline_ack.rs:196` (unstamped bare-MAC) | offline-ack → abort | tx (own boundary) | `fiscal_documents` CAS `SIGNED→ABORTED` (`:422`) + `audit_log` `OFFLINE_ACK_UNSTAMPED_ABORTED`, Warning (`:437`). Returns `Ok(Refused)` so the envelope **commits**. | `OfflineAckUnstampedAbort` |
| 21 | `services/write_path/stage_offline_ack.rs:196` (refused) | offline-ack → refusal | tx (own boundary) | `audit_log` +1 `OFFLINE_ACK_REFUSED`, Warning (`:594`) **only**. 7 callsites: `:215 :227 :255 :267 :279 :356 :380`. Doc rests **SIGNED (non-terminal)**; envelope commits. | `OfflineAckRefused { reason }` |
| 22 | `services/write_path/stage_send.rs:1597` (happy) | send-intent | tx (own boundary — the 4-PRE envelope) | `fiscal_documents` CAS `(Signed\|OfflineLocalAck)→SENDING` (`:1786`, ADR-M3-A9 intent marker) + `fiscal_documents.submission_attempted_at` write-once (`:1804` → `fiscal_documents.rs:2453`) + `transport_trace` INSERT attempt row, `attempt_no=MAX+1`, `is_probe=false` (`:1814` → `transport_trace.rs:138`) + `audit_log` `STAGE_SEND_INTENT_MARKED`, Info (`:1835`) + `delivery_reservation` INSERT `RESERVED_NOT_STARTED` then UPDATE `→CALL_STARTED` + `call_started_at` + `authorized_generation`, **and** `node_state.delivery_generation += 1` + `active_delivery_reservation_id` (`:1873` → `delivery_reservation.rs:530`, incl. `:83`). | `SendIntent(SendIntentFacts)` |
| 23 | `services/write_path/stage_send.rs:1597` (signer-guard refusal) | send-intent → refusal | tx (own boundary) | `audit_log` +1 `SIGNER_CASHIER_MISMATCH`, Warning (`:1690` → `:768`) **only** — no doc, trace or reservation write. Deliberate `Ok`-return so the envelope commits the audit. | `SendIntentSignerRefusedAudit { variant }` |
| 24 | `services/write_path/stage_send.rs:1185` (call site `:1974`) | record | tx (own boundary — the RECORD envelope) | `delivery_reservation` `CALL_STARTED→OUTCOME_OBSERVED`, `apply_state='PENDING_APPLY'` + the sealed evidence tuple, under the **full authority CAS** (`:1188` → `delivery_reservation.rs:668`) + `node_state.mode→'BLOCKED'` (`delivery_reservation.rs:758`) **or** `→'STOP_MODE'` (`delivery_reservation.rs:777`) + `transport_trace` completion `WHERE completed_at IS NULL` (`:1197` → `transport_trace.rs:195`) + `audit_log` outcome row (`:1205` → `:1153`). `rows_affected != 1` ⇒ `AuthorityMismatch` ⇒ whole envelope rolls back. **RECORD owns the node halt; apply owns the release.** | `Record(RecordPlanV1)` |
| 25 | `services/write_path/apply_orchestration.rs:171` | apply (ONLINE CLOSE branch, derivation error only) | **autocommit** | `audit_log` +1 `l0_derive_closing_cash_fallback`, Warning, payload `{doc, fiscal_number, doc_type, error, fallback_kop}`. `let _ =`. Commits **before** the apply envelope at `:215` is opened. **Behaviour-bearing**: on derivation error the close proceeds with `opening_kop` (`:181`), i.e. a possibly wrong `shifts.cash_balance_kop` whose only trace is this row. No dedupe on boot re-drive (`reservation_boot_pass.rs:98`). | `AuditClosingCashFallback` |
| 26 | `services/write_path/apply_orchestration.rs:215` (Accepted) | apply/confirm | tx (own boundary — the APPLY envelope) | `fiscal_documents.server_fiscal_no` stamp (`delivery_reservation.rs:945` → `fiscal_documents.rs:2506`, **unguarded**) + `node_state.last_known_unsigned_xml_sha256` advance for ONLINE-origin (`delivery_reservation.rs:953` → `node_state.rs:164`) + `fiscal_documents` CAS `SENDING→SENT` (`delivery_reservation.rs:958`) + `delivery_reservation.apply_state→'APPLIED'` (`:1006`) + `node_state.active_delivery_reservation_id := NULL` (`:1018`) + optional shift edge (rows 30-32) when `res.applied && ctx.online && server_fiscal_no.is_some()` (`:227`). **This is advance-at-SEND, chain-seed mover #1.** | `ApplyAcceptedOnlineIssuance { shift_edge: Option<ShiftConfirmEdge*> }` |
| 27 | `services/write_path/apply_orchestration.rs:215` (definitive Rejected) | apply/confirm | tx (own boundary) | `fiscal_documents` CAS `SENDING→REJECTED` (`delivery_reservation.rs:978` / `:990`) + on `NodeBlocked` also `node_state.mode→'BLOCKED'` (`delivery_reservation.rs:975`) + `apply_state→'APPLIED'` (`:1006`) + pointer NULL (`:1018`). **No** SFN stamp, **no** seed advance (D2 pre-SENT pin). **There is no document→RMR arm here** — `doc_from_sending` has exactly three targets (`delivery_reservation.rs:957-993`). | `ApplyRejectedPreSent { node_blocked: bool }` |
| 28 | `services/write_path/apply_orchestration.rs:215` (`FnConfigError` −13/−14) | apply/confirm | tx (own boundary) | `fiscal_documents` CAS `SENDING→ERROR_RETRYABLE` (`delivery_reservation.rs:985`) + `apply_state→'APPLIED'` (`:1006`) + pointer NULL (`:1018`). | `ApplyErrorRetryable` |
| 29 | `services/write_path/apply_orchestration.rs:215` (`PreconditionFailed` / `SigningFailed`) | apply/confirm | tx (own boundary) | **No** document transition; `delivery_reservation.apply_state→'APPLIED'` (`:1006`) + `node_state.active_delivery_reservation_id := NULL` (`:1018`) only. | `ApplyNotSubmitted` |
| 30 | `services/write_path/stage_send.rs:1512` (invoked from `apply_orchestration.rs:230` / `:243`) | apply/confirm — shift edge | tx-bound (**inside** the apply envelope) | `shifts.state` CAS (edge 3 `Opening→Opened`, edge 10 `Closing→Closed`) + `node_state.shift_state` / `current_shift_id` mirror (`shift/transition.rs:59` → `shifts.rs:350` + `transition.rs:133`) + on the Closed edge `shifts.cash_balance_kop := closing_cash_kop` (`:1519` → `shifts.rs:202`, **unguarded**). `closing_cash_kop` is derived **outside** the tx (`apply_orchestration.rs:208-212`) and is not re-read. | `ShiftConfirmEdgeApplied { to, closing_cash_kop }` |
| 31 | `services/write_path/stage_send.rs:1530` | apply/confirm — shift edge | tx-bound (inside the apply envelope) | `audit_log` +1 `SHIFT_CONFIRM_EDGE_NOOP`, Info (`:1569`). Benign idempotent arm; the SENT commit stands. | `ShiftConfirmEdgeNoopAudit` |
| 32 | `services/write_path/stage_send.rs:1544` (and `:1501`, `shift_id == None`) | apply/confirm — shift edge | tx-bound (inside the apply envelope) | `audit_log` +1 `SHIFT_CONFIRM_EDGE_DRIFT`, **Critical** (`:1569`). Returns `Ok` — the Sent/APPLIED commit **stands**; this audit is the only durable witness of a shift/doc divergence. | `ShiftConfirmEdgeDriftAudit` |
| 33 | `services/write_path/kvt2_advance.rs:294` (entry `inline.rs:1024`) | kvt-advance (Envelope 1a, Sent-entry) | tx (own boundary) | `document_files` INSERT OR REPLACE `Kvt1Raw` (`:297` → `document_files.rs:125`) + `fiscal_documents` CAS `SENT→KVT1` **stamping `first_kvt1_at`** (`:306` → `fiscal_documents.rs:339-349`) + CAS `KVT1→KVT2` (`:319`) + `consecutive_holds = 0` (`:333` → `fiscal_documents.rs:2617`) + `audit_log` `OFFLINE_DRAIN_KVT2_ADVANCED`, Info, payload carries `attempt_no` (`:335`). **The only advance envelope the fiscalize path can reach** — `inline.rs:1029` passes `DocState::Sent` literally, so Envelope 1b (`kvt2_advance.rs:384`) is unreachable here. | `KvtAdvanceFromSent` |
| 34 | `services/write_path/stage_finalize.rs:249` (entries `kvt2_advance.rs:218`, `z_builder.rs:136`) | finalize | tx (own boundary) | `fiscal_documents` CAS `KVT2→ACK` (`:253`) + `ingress_inbox` `PROCESSING→DONE` (`:307` → `ingress_inbox.rs:458`) + `outbox` INSERT `(document_id PK, fiscal_number, sequence_no=lnd, payload_sha256)` (`:316` → `outbox.rs:57`) + `audit_log` `STAGE_FINALIZE_ACK`, Info (`:338`, `entity_id` in **Debug** format, unlike every other site). **Touches `node_state` not at all** — the module header at `:6-12` claiming a seed advance is stale since A.3 (`:286-300`). | `FinalizeAck` |
| 35 | `services/write_path/inline.rs:576` | refusal/terminalise (pre-acquire) | tx (own boundary) | `ingress_inbox` `NEW→PROCESSING` (`:579` → `ingress_inbox.rs:288`) then `PROCESSING→REJECTED` (`:582` → `ingress_inbox.rs:414`) + `audit_log` `<event>` on entity `ingress_inbox` (`:589`) — **one tx**. `acquire_lease → None` ⇒ `NotNew`, **zero mutation**. Entry points: `:679` `INLINE_Z_SURFACE_NOT_READY`, `:701` `INLINE_BUILD_REJECT`, `:810` `INLINE_ACQUIRE_ERROR`, `:1792` `INLINE_Z_NODE_READ_ERROR`, `:1809` `INLINE_Z_NO_OPEN_SHIFT`, `:1868` `INLINE_Z_QUIESCENCE_PENDING`, `:1885` `INLINE_Z_QUIESCENCE_ERROR`, `:1907` `INLINE_Z_AGGREGATE_ERROR`, `:1927` `INLINE_Z_BUILD_REJECT`. Known letter-gap at `:608-613`. | `PreAcquireTerminalise { event }` |
| 36 | `services/write_path/inline.rs:389` | refusal/terminalise (post-acquire) | tx (own boundary) | `ingress_inbox` `PROCESSING→REJECTED` (`:392`) + **conditionally** `fiscal_documents` `{PREPARED,SIGNED}→ABORTED` for the same `request_id` (`:429`, WHERE at `:410` excludes SENDING/SENT/…) + `audit_log` `INLINE_REFUSED_DOC_ABORTED` on entity `fiscal_document` (`:441`, dangling case only) + `audit_log` `<event>` on entity `ingress_inbox` (`:455`, always) — **all four in ONE tx** (the #192 pin). Fail-closed: `!marked` (`:393`) or non-Applied CAS (`:433`) ⇒ whole tx rolls back **including the audits**. Entry points: `:865` `INLINE_SIGN_FAIL`†, `:877` `INLINE_DISPATCH_ERROR`†, `:884` `INLINE_DISPATCH_REFUSED`†, `:903` `INLINE_OFFLINE_REFUSED`†, `:913` `INLINE_SEND_ERROR`, `:944` `INLINE_Z_SHIFT_REJECT`, `:951` `INLINE_SEND_REJECT`, `:995` `INLINE_RESOLVE_TERMINAL`, `:1104` `INLINE_ADVANCE_DRIFT`, `:1124` `INLINE_RESOLVE_TERMINAL`, `:1166` `INLINE_CONFIRM_DRIFT` († = the four arms that actually trip the doc abort). | `RefusalTerminalise { event, code }` — the abort is the envelope's own sweep, not a plan field |
| 37 | `services/write_path/inline.rs:831` | refusal/terminalise (`WorkerProcessResult::Noop` — foreign lease) | **autocommit** | `audit_log` +1 `INLINE_NOOP_UNEXPECTED`, **Critical**, entity `ingress_inbox` (`audit_log.rs:39`). Error only logged (`:844`). This arm deliberately does **not** terminalise — it is this row's sole durable mutation. | `AuditNoopUnexpected` |
| 38 | `services/offline_sync/backlog_drain.rs:2493` (entries `inline.rs:289` ⚠dormant, `:351`, `:531`) | escalation (non-escalatable shift arm) | **autocommit** | `audit_log` +1 Critical, one of `INLINE_ADVANCE_CHAIN_SEED_MISMATCH_NO_SHIFT` / `INLINE_Z_SHIFT_REJECT_NO_SHIFT` / `INLINE_OFFLINE_LIFECYCLE_ABORT_NO_SHIFT`. Error **is** propagated (`.map_err(BootError::Database)?`). **6th fiscalize-reachable autocommit audit** — outside `services/write_path/`. | `AuditEscalateNoShift { event }` |
| 39 | `services/offline_sync/backlog_drain.rs:2513` (entries `inline.rs:289` ⚠dormant, `:351`, `:531`) | escalation | tx (own boundary) | `shifts.state → 'REQUIRES_MANUAL_RECONCILIATION'` + `node_state.shift_state` mirror (`shift/transition.rs:59`) + on `TransitionOutcome::Applied` `audit_log` Critical (`:2534`). **Ordering pin:** the CAS source `from_state = ns.shift_state` is a **pool read in the caller** (`inline.rs:285` / `:340` / `:512`) — a read-outside/write-inside window on the escalation seam. Idempotent (already-RMR ⇒ no re-CAS, no re-audit). | `EscalateShiftToManualRecon { event, from }` |

#### A.1.a DDL-level effects that ride these envelopes (no separate variant — but the twin-DB oracle must reproduce them)

These are invisible to any per-file Rust reader and are **not** in the row set above; they execute inside the enclosing envelope and can abort it.

**Nested `updated_at` triggers** (one extra UPDATE per applied UPDATE, unconditional, no `WHEN`):
- `fd_updated_at` — live at `migrations/031_fiscal_documents_epz_doctype.sql:189` (earlier copies `001_baseline.sql:504`, `025:203`, `030:233`). Fires on **every** `fiscal_documents` UPDATE on the path: rows 14, 15, 16, 17, 19, 20, 22, 26, 27, 28, 33, 36. It is a **self-referential AFTER UPDATE on the same table**, correct only because `PRAGMA recursive_triggers` is OFF — `db/mod.rs` sets `foreign_keys`, WAL, `synchronous FULL`, `busy_timeout` and never touches `recursive_triggers`. Enabling it anywhere makes every doc-state CAS recurse infinitely.
- `shifts_updated_at` (`001_baseline.sql:511`) — rows 11, 30, 39.
- `node_state_updated_at` (`001_baseline.sql:551`) — rows 11, 14, 19, 22, 24, 26, 27, 30, 39.
- `delivery_reservation_updated_at` (`033_delivery_reservation_activation_schema.sql:313`) — rows 22, 24, 26-29.

**`RAISE(ABORT)` guards reachable from the 4-PRE / RECORD / APPLY envelopes** — each can roll back an entire fiscalize envelope for a reason **no Rust predicate at the callsite expresses**:
- `delivery_reservation_no_replace` — **live version `035_delivery_reservation_call_once_and_fence.sql:63`** (not the 033 copy). Aborts the INSERT at row 22 on four independent conditions: `reservation_id` collision, `(document_id, attempt_no)` collision, an **FN-wide active fence** (`state IN ('RESERVED_NOT_STARTED','CALL_STARTED') OR (state='OUTCOME_OBSERVED' AND apply_state='PENDING_APPLY')` for **any** doc on the same `fiscal_number`), and a lifetime document-ever-started call-once. **A HELD `PENDING_APPLY` reservation on doc A aborts the 4-PRE envelope of unrelated doc B on the same FN** — this is the durable mechanism behind "STOP_MODE wedges the FN", and it lives in SQL, not Rust.
- `delivery_reservation_insert_state` (`033:253`), `delivery_reservation_cs_pairing_insert` (`034:30`), `delivery_reservation_evidence_insert` (`036:92`) — row 22.
- `delivery_reservation_transition` (`033:269`), `delivery_reservation_immutable` (`033:285`), `delivery_reservation_evidence_immutable` (`036:239`), `delivery_reservation_cs_pairing_update` (`034:35`), `delivery_reservation_oo_completeness` (`034:43`), `delivery_reservation_clean_accept_node_effect` (`034:52`), `delivery_reservation_evidence_mandatory_update` (`037:48`), and `delivery_reservation_evidence_matrix_update` — **live version `038_delivery_reservation_unknown_status_probe.sql:44`** (036:117 was dropped) — row 24. The matrix trigger is a **second, independent** enforcement of the sealed algebra that `stage_send::build_record_args` builds in Rust; a Rust/SQL drift surfaces as a `sqlx` error that rolls back the whole RECORD envelope.
- `node_state_delivery_generation_monotone` (`034:22`), `node_state_delivery_generation_check` (`033:364`), `node_state_active_reservation_id_check` (`033:357`) — rows 22, 26-29.
- `delivery_reservation_apply_state_transition` (`033:328`) — legal edges `NULL→PENDING_APPLY→APPLIED` only — rows 26-29.
- `offline_codes_consumed_immutable` (`001_baseline.sql:458`) — BEFORE UPDATE ABORT when `OLD.consumed_at IS NOT NULL`; masked by `acquire_code_tx`'s own WHERE but is the DDL half of the single-use pin — rows 14, 15.
- `ux_fd_fn_zrn` (`001_baseline.sql:378`; live copy `031:173`; partial UNIQUE on `(fiscal_number, z_report_number)`) — backstop inside row 14.
- `ux_shifts_one_open_per_fn`, `ux_offline_codes_consumed_by_doc`, `outbox` PK on `document_id` — backstops inside rows 11, 14/15, 34.

**Non-obvious REPLACE semantics:** `document_files::replace_tx` (`document_files.rs:132`) is `INSERT OR REPLACE` and does **not** list `created_at`, which has `DEFAULT (CURRENT_TIMESTAMP)` (`001_baseline.sql:363-370`). Every re-drive of row 33 **destroys the original Kvt1Raw persistence timestamp**. A twin-DB comparison on `document_files.created_at` will differ purely from re-drive count.

#### A.1.b Explicitly excluded (refuted false positives — do **not** carry into the spec)

- **The whole of `services/write_path/mac_recovery.rs` is DEAD.** `run_mac_recovery` (`:356`) has zero `src/` callers; `stage_send.rs:1464-1469` states CS-3 S7-1 R3 deleted the loop. Therefore `mac_recovery.rs:543/590/628` are **not** fiscalize `append_tx` sites, and `fiscal_documents.rs:2560 mac_recovery_claim_counter_tx` is **not** `phase=escalation`. Its largest envelope, `mac_recovery.rs:478` (MR-PERSIST — a raw **unguarded** `UPDATE fiscal_documents SET previous_hash=?, unsigned_xml_sha256=? WHERE document_id=?` at `:519`, plus `document_files::replace_tx` ×2 at `:531`/`:534`), is a fifth chain-field writer with no witness row — the `PRRO_GATE-c88` shape — and must stay out of scope until a producer exists.
- `runtime/ingress/canonical_builder.rs:225 terminalize_rejected_tx` (and its inner `:231`, `:246`) — zero `src/` callers; `inline.rs` imports only `build_canonical` (`inline.rs:39`) and routes build rejects through row 35.
- `kvt2_advance.rs:384` Envelope 1b and its inner `:410` / `:412` — unreachable from inline (`inline.rs:1029` passes `DocState::Sent`). Recovery-lane only. Were it ever ruled in, it needs its **own** variant `KvtAdvanceFromKvt1` (no `SENT→KVT1` CAS ⇒ **never** stamps `first_kvt1_at`; `from_state` hardcoded `'KVT1'`; payload **omits** the `attempt_no` key rather than emitting `null`).
- `apply_orchestration.rs:215` does **not** have a `RequiresManualReconciliation` document target. The fiscalize path has **no document-level RMR mutation at all**; every RMR it reaches is shift-level (rows 38-39).
- Nothing under `services/write_path/` writes the `offline_sessions` **table**; only `offline_codes` and the doc's own `offline_session_id` column move.
- Dead-but-dangerous pool-bound autocommit siblings, all verified zero `src/` callers — list them in the spec as "not a plan / adoption hazard": `node_state.rs:135 seed_prevhash` (**unguarded chain-seed write, no witness row**), `fiscal_documents.rs:269 insert_prepared`, `shifts.rs:143 insert_created`, `shifts.rs:317 transition` (**bypasses the `node_state.shift_state` mirror**; NOT autocommit — it takes `&mut WriteTxConn`, so it is tx-bound and is listed here only for the bypass), `signing_config_snapshots.rs:83 insert_or_get_id`. Also dead: `fiscal_documents.rs:416 transition_to_offline_local_ack_tx` (zero call sites; several `stage_send` comments still describe the fused version as the invariant source).

---

### A.2 Read-only probes and empty-commit branches — **NOT plans**

| file:line | what it is | takes RESERVED lock? | why it is not a plan |
|---|---|---|---|
| `db/repositories/ingress_inbox.rs:127` | Replay / Conflict branch of `insert` — returns from inside the `with_immediate` after only the probe SELECT | **Yes** | Commits with **zero** writes; a writer-serialisation cost with no plan. |
| `services/write_path/inline.rs:1310` `enforce_offline_close_reserve` | `with_immediate` used purely for a consistent read snapshot: `current_active_session_id_tx` (`:1314`), free-code `COUNT(*)` (`:1322`), `doc_state_by_request_id_tx` (`:1329`) | **Yes** | Refusal is **row-less** (`OFFLINE_CODE_RESERVE_HELD`, `:1372`); read failure fail-closes `Internal{ACQUIRE_INTERNAL}` (`:1334`). |
| `services/write_path/inline.rs:1401` `enforce_time_budgets` | pool reads only via `time_budget::compute_budgets_for_fn`; called unconditionally from `run_staged` at `inline.rs:1417` | **No `with_immediate` at all** | Row-less `OfflineRefused` (24h shift / 36h session / 168h month) or fail-closed `Internal{ACQUIRE_INTERNAL}`. The only pre-mint gate of the three that takes no lock. |
| `services/write_path/inline.rs:1539` `ensure_offline_session_begin` | `with_immediate` for reads: `current_active_session_id_tx` (`:1543`), `doc_state_by_request_id_tx` (`:1549`), offline-code EXISTS (`:1552`) | **Yes** | Three no-write outcomes (`:1576` proceed, `:1600` / `:1628` row-less 503); only the mint at `:1612` is a plan (row 6). |
| `services/write_path/inline.rs:1042` | best-effort read-only `terminal_outcome_by_request_id` | No | Surfaces `first_kvt1_at`; no write. |
| `services/write_path/stage_acquire.rs:68` | pool SELECT `peek_fiscal_number_by_request_id` (`ingress_inbox.rs:257`) | No | Advisory; `None` ⇒ Noop with **no envelope opened**. Race re-checked by the lease CAS at `:222`. |
| `services/write_path/stage_acquire.rs:73` | cross-DB pool read on `pool_secure` (`tax_snapshot.rs:78`) | No | Deliberately hoisted out of the envelope (INV-1). |
| `services/write_path/stage_acquire.rs:99` / `:106` | pool SELECTs: pending doc peek (`fiscal_documents.rs:1898`), snapshot reload (`signing_config_snapshots.rs:165`) | No | Advisory; authoritative check is `get_pending_by_request_id_tx` at `:477`. `:106`'s **failure** opens row 10. |
| `services/write_path/stage_acquire.rs:205` | pool SELECT `opening_carry_for_fn` (`cash_ledger.rs:411`) | No | Read-outside / write-inside window: the value lands as `shifts.cash_balance_kop` at `:906`/`:973`. |
| `services/write_path/stage_acquire.rs:215` (Noop arm, `:224`) | lease CAS missed | Yes | Envelope commits an **empty** diff. |
| `services/write_path/stage_acquire.rs:665` | the file's only raw `sqlx::query` — `SELECT COUNT(*) FROM offline_codes …`, executed **inside** the main write envelope | (inherits) | A READ. A naive `grep sqlx::query` flags it as a mutation; it reserves/consumes nothing. |
| `services/write_path/stage_acquire.rs:145` (loser arm) | guarded CAS returned `rows_affected = 0` | Yes | `Noop`, **no audit** (thundering-herd spam guard); empty commit. |
| `services/write_path/stage_sign.rs:251` | pool read `fn_config::get` (tax_number) | No | The **only** pool-bound DB touch in `stage_sign.rs`, and it is a read — the file has **zero** autocommit writes. |
| `services/write_path/dispatch.rs:131` | pool read `node_state::get` | No | **Routing hint only** by the module's own contract (`:31-42`); the authoritative re-read happens inside `stage_offline_ack`'s / `stage_send`'s envelope. The mode may flip in between — intentional. |
| `services/write_path/stage_send.rs:1654` | bare `SELECT fs_mode FROM fiscal_documents` **inside** the 4-PRE write tx | (inherits) | READ; gate for the GO_ONLINE mode-race refusal, whose branch commits an **empty** write set. |
| `services/write_path/stage_send.rs:1597` (5 early-return branches) | `DocumentMissing` (`:1603`/`:1793`), `StateConflict` (`:1629`/`:1789`), `OfflineDocRoutedOnline` (`:1659`), `EnvelopeBuildFailed` (`:1725`/`:1730`/`:1744`/`:1754`), `SignedArtifactMissing` (`:1700`) | Yes | All return `Ok(...)`, so the tx **commits an empty write set**. |
| `services/write_path/submit.rs:87` | the sole wire door | No | **Zero** DB: no `with_immediate`, no `sqlx`, no repository call, no pool handle. `transports/dps/grpc.rs:254` asserts `assert_not_in_with_immediate("send_chk_observed")` — INV-1 runtime-enforced. Both refusal paths (`:60`, `:76`) do zero wire I/O and zero DB. |
| `services/write_path/apply_orchestration.rs:57` / `:83` / `:139` | pool reads outside the tx (INV-1) | No | `None` from `load_apply_context` makes the envelope run `apply_outcome` alone with no shift edge. |
| `services/write_path/apply_orchestration.rs:215` (stale/superseded generation) | `apply_outcome` returns `applied=false` | Yes | **Zero** mutations, yet the tx commits (empty). |
| `services/write_path/apply_orchestration.rs:215` (`HeldNotAutoRelease`) | −12 MacReseedPending / −6 OperatorEscalation / SubmittedUnknown / offline-origin reject / NULL evidence | Yes | Propagates `Err` through `with_immediate` ⇒ **whole envelope rolls back**. The hold *is* the absence of any durable write; callers must treat it as expected, not fatal. |
| `services/write_path/stage_finalize.rs:253` (Conflict / NotFound) | `AlreadyAcked` / `StateConflict` / `DocumentMissing` | Yes | All return `Ok` early ⇒ empty commit: **no** inbox DONE, **no** outbox row, **no** audit. |
| `services/offline_sync/kvt2_confirm.rs:301` `classify_check_result` | pure `Result<CheckAck,DpsError> → Kvt2ConfirmOutcome` match | No | **Zero DB.** The **only** part of `kvt2_confirm.rs` the inline path touches (`inline.rs:45-47`, called at `:101` with `(SentFresh, None, false)`). **Negative finding to record verbatim: no DB-writing function of `kvt2_confirm.rs` is reachable from `inline::run`.** Two outcome variants are structurally unreachable inline and `inline.rs:112`/`:122` `unreachable!()` on them — a classifier regression **panics the request**, it does not corrupt the ledger. |
| `runtime/ingress/z_builder.rs:122` / `:141` | pool reads `list_shift_pending_receipts_for_z_quiescence` (`fiscal_documents.rs:893`) | No | Pass-2 re-read; no tx, no write. `build_z_canonical` (`z_builder.rs:166`) is pure — zero DB. |
| `runtime/ingress/convert.rs:1187` `aggregate_z_payload_for_shift` | pool SELECTs over `fiscal_documents` + `signing_config_snapshots` | No | Read-only; `convert.rs` has zero `with_immediate` and zero `audit_log`. |
| `services/write_path/auto_z.rs:101` / `:113` / `:184` | `node_state::get`, `time_budget::compute_budgets_for_fn`, the SHIFT_OPEN identity-recovery JOIN | No | Pure pool reads. The `AUTO_Z_NO_SHIFT_OPEN_DOC` escalation (`:206`) persists **nothing**. |
| `services/write_path/stage_offline_ack.rs:202/208/252/376/417` | in-envelope reads: `fn_fence_active_tx` (S7-2, INACTIVE today), `node_state::get_tx`, `fetch_offline_ack_inputs_tx`, `current_active_session_id_tx`, `read_offline_stamp_tx` | (inherits) | No plan of their own; `fn_fence_active_tx` fail-closed `Err` ⇒ rollback. |
| `services/write_path/stage_sign.rs:1116` | `delivery_reservation::fn_fence_active_tx` | (inherits) | READ; `true` ⇒ `Err` ⇒ the **whole 3-PRE envelope** rolls back (CS-3 S7-2 fence, INACTIVE today). |
| `services/write_path/stage_finalize.rs:256` / `:279` | `fetch_send_inputs_tx`, `fetch_finalize_inputs_tx` | (inherits) | In-envelope reads; FN / request_id / lnd / hashes come from the **doc row**, never the caller (W8 F1). |

---

### A.3 Multi-commit sequences the twin-DB harness must snapshot between

Every arrow below is a crash boundary; the harness must be able to stop after each and compare. **Baseline: one online SELL is 8 independent commits** — `stage_acquire.rs:215` → `stage_sign.rs:273` → `stage_sign.rs:549` → `stage_send.rs:1597` → `stage_send.rs:1974` → `stage_send.rs:1992` → `kvt2_advance.rs:294` → `stage_finalize.rs:249`.

1. **Ingress intake / release** — `handler.rs:642` → *fiscalize* → `handler.rs:741`. Gap 1: durable `NEW` row, no doc. Gap 2 (fiscalize `Err`): the `NEW` row survives and **every retry of that idempotency key answers `202 IN_PROGRESS` forever** until the reaper; `handler.rs:735-740` calls the release "LOAD-BEARING".
2. **B10 lazy-BEGIN** — `inline.rs:1700` → `inline.rs:1744` (nested full pipeline, its own 6-8 commits) → parent `stage_acquire.rs:215`. Gap 1 wedges the FN: the re-drive hits the Replay/Conflict arm (`inline.rs:1707-1714`) and fail-closes **`503 OFFLINE_SESSION_BEGIN_PENDING` permanently** until recovery. Gap 2 leaves an issued BEGIN at `OFFLINE_LOCAL_ACK` with no parent doc (the intended crash-safe shape).
3. **Z-quiescence loop** — `z_builder.rs:128-139`: **N separate commits**. Mid-loop crash ⇒ first *k* docs durably ACK + inbox DONE + outbox rows; rest at KVT2. Bounded to the leading contiguous KVT2 run in `ORDER BY lnd`.
4. **Z-dispatch Pending — a THREE-commit branch** — `inline.rs:1827` (N commits) → `inline.rs:1858` (autocommit audit) → `inline.rs:1868` (terminalise envelope). Same shape at `:1885`, `:1907`, `:1927`. Client contract: retry with a **new** idempotency key (same-key replay resolves to `500 INBOX_REJECTED`).
5. **Auto-Z tick** — `auto_z.rs:132` (N commits) → `auto_z.rs:146` (autocommit audit) → returns `NotDue`. The tick can commit durable `KVT2→ACK` finalizes **plus outbox rows and then mint no Z at all**. Sibling `Err` arm (`auto_z.rs:165-176`) writes nothing durable after those same N commits.
6. **Auto-Z intake** — `auto_z.rs:240` → `auto_z.rs:268`. Gap: durable synthetic `NEW` Z row, no Z doc; next tick's Replay re-drives it (INV-4).
7. **acquire → pin** — `stage_acquire.rs:215` → `stage_sign.rs:273`. Gap: `PREPARED` doc + consumed lnd + **committed shift edge**, unpinned.
8. **pin → crypto → persist** — `stage_sign.rs:273` → *(crypto, no tx)* → `stage_sign.rs:549`. Gap: doc `PREPARED`-but-pinned with the **Z number already consumed** (`:352`) and, offline, an **offline DPS code already consumed and stamped** (`:1121`/`:1128`). Neither is ever released; Z numbering acquires permanent gaps on a failed sign. Boot re-drive **must** land on the `is_pinned` branch (`:325`) — and note that branch is not read-only (row 15).
9. **sign → deterministic abort** — `stage_sign.rs:537` → `stage_sign.rs:833` (its own third envelope). Gap: a pinned doc holding a consumed Z number / offline code, still `PREPARED`.
10. **dispatch refusal** — `dispatch.rs:226` (autocommit) → `inline.rs:884` (`terminalise_inbox`) → `inline.rs:489` (shift-class only). Gap 1: durable `WRITE_PATH_DISPATCH_REFUSED` with the **inbox still PROCESSING and the doc still SIGNED** — a non-terminal doc at a quiescent boundary (#192 class) until boot.
11. **offline-ack refusal** — `stage_offline_ack.rs:196` commits `OFFLINE_ACK_REFUSED`/`OFFLINE_ACK_UNSTAMPED_ABORTED` → `inline.rs:903` `terminalise_inbox` → `inline.rs:489`. Gap: refusal audit durable, doc still `SIGNED`, inbox still `PROCESSING`.
12. **The send core, three boundaries around the wire** — `stage_send.rs:1597` → **wire `:1923`** → `stage_send.rs:1974` (`:1185`) → `stage_send.rs:1992` (`apply_orchestration.rs:215`). Gap A (straddles the wire): doc `SENDING`, reservation `CALL_STARTED`, trace row open, generation bumped — DPS may or may not hold the doc; **boot must not re-wire** (`resume_crashed_reservation` → `STOP_MODE`). Gap B: evidence + node halt + completed trace are durable, but the **doc is still `SENDING`, no `server_fiscal_no`, the chain seed has NOT advanced, and the shift is still `Opening`/`Closing`**.
13. **Apply's autocommit prelude** — `apply_orchestration.rs:171` → `apply_orchestration.rs:215`. Gap: fallback audit durable, no apply; the boot re-drive re-derives and can append a **second identical audit row — no dedupe**.
14. **Signer refusal — up to four boundaries** — `stage_send.rs:1597` (audit alone) → `inline.rs:942` escalate → `inline.rs:944` terminalise (aborts the still-`SIGNED` doc) → `inline.rs:489`.
15. **Shift-class reject** — `inline.rs:942` → `backlog_drain.rs:2513` (or the `:2493` autocommit) → `inline.rs:944`. Gap: shift durably at `RequiresManualReconciliation` with the inbox still `PROCESSING`.
16. **advance → finalize** — `kvt2_advance.rs:294` → `kvt2_advance.rs:218` → `stage_finalize.rs:249`. Gap: doc durably `KVT2` with Kvt1 evidence persisted, **inbox still `PROCESSING`, no outbox row, no ACK audit**.
17. **advance drift — a third boundary** — Envelope 2 `StateConflict`/`DocumentMissing` ⇒ `StructuralDrift` ⇒ `inline.rs:1104` terminalise: a durably `KVT2` doc beside a `REJECTED` inbox (the intentional audited divergence, INV-8).
18. **abort → escalate** — `inline.rs:389` (atomic inside — the #192 pin holds) → `inline.rs:489` → `backlog_drain.rs:2513`/`:2493`. Gap: a durably `ABORTED` shift-class doc with the shift still `OpenedLocalPendingDrain`/`ClosingLocalPendingDrain` — an orphaned pending-drain shift whose only exit (edge 5/13) needs the now-dead anchor doc. Named in-code at `inline.rs:485-488`; boot sweep SW-2 re-runs it.
19. *(dormant)* `inline.rs:1084` → `inline.rs:289` chain-seed-mismatch escalate — no live producer (`StageFinalizeError::ChainSeedMismatch` declared at `stage_finalize.rs:95`, **constructed nowhere**). Keep the boundary in the model, drive it only by injection.

---

### A.4 Best-effort / swallowed writes — equivalence implications

**Round-7 correction — the wildcard is WITHDRAWN.** An earlier reading modelled these rows as
*may-or-may-not-exist* for the twin comparison. That is wrong: both twins run under ONE fault
schedule, so a best-effort write either succeeds on both sides or fails on both, and a wildcard
would mask exactly what these rows are for — a lost forensic audit. **They are compared.** What
this list is for instead: (a) production readers must not infer "no row ⇒ no event"; (b) any
harness divergence in these rows is a FINDING, not noise; (c) each is a place where an injected
fault (a deliberate, symmetric one) would legitimately produce a compared-and-equal absence.

**Result fully discarded (`let _ =`) — a failed write is invisible:**
1. `services/write_path/apply_orchestration.rs:171` — `l0_derive_closing_cash_fallback`. **The most consequential**: it is the sole witness of a possibly wrong `shifts.cash_balance_kop` (the close proceeds with `opening_kop`, `:181`). Also duplicable with no dedupe on boot re-drive.
2. `services/write_path/inline.rs:1858` — `INLINE_Z_QUIESCENCE_PENDING`.
3. `services/write_path/auto_z.rs:146` — `AUTO_Z_QUIESCENCE_PENDING`.
4. `runtime/ingress/handler.rs:673` — `SEAM_OK_WITH_FAILURE_STATE`.
5. `runtime/ingress/handler.rs:715` — `SEAM_REQUEST_ID_MISMATCH`.

**Error caught and only logged — row can be absent:**
6. `services/write_path/inline.rs:831` — `INLINE_NOOP_UNEXPECTED`, **Critical**, `tracing::error!` at `:844`. (This arm never terminalises — it is a single-write branch, not a two-commit sequence.)
7. `services/write_path/inline.rs:489` → `:546` — the orphan-shift RMR escalation's `Err` is swallowed: **the compensation can silently not happen**, and must not mask the client's typed refusal.
8. `services/write_path/stage_sign.rs:537` — `abort_deterministic_defect`'s whole `Result` is matched only for logging (`:855-879`); a failed abort leaves the doc `PREPARED` and the original sign error is returned verbatim regardless.
9. `services/write_path/auto_z.rs:165-176` — a quiescence-pass `Err` writes **nothing at all** after possibly N committed finalizes; only `tracing::error!`.
10. `runtime/ingress/z_builder.rs:136-139` — non-`Acked` **`Ok`** outcomes (`AlreadyAcked` / `StateConflict` / `DocumentMissing`) are swallowed by `.map_err`; only a true `Err` aborts the pass.

**Structural-breach signals discarded although the repo docs say "fail-loud":**
11. `services/write_path/kvt2_advance.rs:333` drops `reset_consecutive_holds_tx`'s `bool` — `fiscal_documents.rs:2611-2613`: *"`rows_affected == 0` → missing doc row (structural breach); returned bool lets caller fail-loud."* (Harmless in practice: the preceding CAS would already have failed.)
12. `services/write_path/stage_sign.rs:571` drops `update_unsigned_xml_sha256_tx`'s `bool` — `fiscal_documents.rs:2108-2110`. A row that vanished mid-envelope goes undetected, **and this is exactly the value that later becomes the chain tip** via `active_chain_tip_unsigned_xml_sha256`.

**NOT best-effort (corrections — these DO propagate and must be modelled as fail-closed):**
- `services/write_path/dispatch.rs:226` — `.await?` at `:235` propagates; `inline` maps it to `DISPATCH_INTERNAL` and still terminalises. The module's "fire-and-forget" comment (`:208-211`) is wrong.
- `services/offline_sync/backlog_drain.rs:2493` — `.map_err(BootError::Database)?`, propagated.
- `services/write_path/inline.rs:389` — a failed audit **rolls the whole refusal envelope back**, including both audit rows; the only remaining trace is `tracing::error!` at `:473`.

---

### A.5 Site → variant mapping (NOT a second declaration)

> **Round-8 conversion.** A.5 used to restate the enum, which let it drift from §5.1 (stale names
> `SendIntentAuthorize` / `RecordOutcome`, shell rows, and the unreachable `ApplyNotSubmitted`).
> **The type is declared once, in §5.1 (+ §5.1.1/§5.1.2/§5.1.3).** What follows is the mapping
> from Appendix-A evidence rows to that type — the artefact R6-14's drift gate consumes.

| A.1 row(s) | site (`file:line`) | §5.1 variant | scope |
|---|---|---|---|
| 1 | `runtime/ingress/handler.rs:642` | — | **shell** (§2.5) |
| 2, 3 | `handler.rs:673`, `:715` | — | **shell** |
| 4 | `handler.rs:741` (+ audits `:749`, `:776`) | — | **shell**; only reachable via `FiscalError::NotImplemented`, which `InlineWritePath` does not produce |
| 5, 8 | `auto_z.rs:240`, `auto_z.rs:146` | — | **shell** |
| 6 | `inline.rs:1700` | `InboxSyntheticBeginInsert(SyntheticBeginPlan)` | in |
| 7 | `z_builder.rs:136` ×N | `FinalizeAck(FinalizePlan)` ×N | in (also invoked BY the shell, §2.5) |
| 9 | `inline.rs:1858` | `Audit(AuditPlan{site: ZQuiescencePending})` | in |
| 10 | `stage_acquire.rs:145` | `AcquireSnapshotReloadReject(SnapshotRejectPlan)` | in |
| 11 | `stage_acquire.rs:215` Proceed | `AcquireProceed(AcquireProceedPlan)` | in |
| 12 | `stage_acquire.rs:215` Resumed | `AcquireResume(AcquireResumePlan)` | in |
| 13 | `stage_acquire.rs:215` Rejected (16 callsites) | `AcquireReject(AcquireRejectPlan)` | in |
| 14 | `stage_sign.rs:273` fresh | `SignPinFresh(SignPinFreshPlan)` | in |
| 15 | `stage_sign.rs:273` re-entry (`:330`/`:379`) | `SignPinReentry(SignPinReentryPlan)` | in — **not read-only** |
| 16 | `stage_sign.rs:549` | `SignPersist(SignPersistPlan)` | in |
| 17 | `stage_sign.rs:833` | `SignDefectAbort(SignDefectAbortPlan)` | in |
| 18-20 | `stage_offline_ack.rs:196` (happy / unstamped-abort / refused) | `OfflineAckCommit` / `OfflineAckUnstampedAbort` / `OfflineAckRefused` | in |
| 21 | `dispatch.rs:226` | `Audit(AuditPlan{site: DispatchRefused})` — **not** best-effort (it propagates, A.4) | in |
| 22 | `stage_send.rs:1597` (4-PRE happy) | `SendIntent(SendIntentFacts)` → `SendIntentCommitted` | in |
| 23 | `stage_send.rs:1690` | `SendIntentSignerRefusedAudit(SignerRefusedPlan)` | in |
| 24 | `stage_send.rs:1185` (call site `:1974`) | `Record(RecordPlanV1)` | in |
| 25 | `apply_orchestration.rs:171` | `Audit(AuditPlan{site: ClosingCashFallback})` | in |
| 26 | `apply_orchestration.rs:215` Accepted | `ApplyAcceptedOnlineIssuance(ApplyAcceptedPlan)` | in |
| 27 | `:215` definitive Rejected | `ApplyRejectedPreSent(ApplyRejectedPlan)` | in |
| 28 | `:215` `FnConfigError` (−13/−14) | `ApplyErrorRetryable(ApplyErrPlan)` | in |
| — | `:215` hold leaf (`ApplyError::HeldNotAutoRelease`, `delivery_reservation.rs:1002`) | `ApplyHeldTransient(ApplyHeldPlan)` → `Held` | in — **no durable site**: the apply tx rolls back, which is why A.1 has no row for it; its STOP rides in the record tx (row 24) |
| 29 | `:215` `PreconditionFailed`/`SigningFailed` | — | **RESERVED, unreachable**: `stage_send.rs:829-830` — "a `NotSubmitted` certainty … never reaches record" |
| 30-32 | `stage_send.rs:1512` / `:1530` / `:1544` | `ShiftConfirmEdge::{Applied,NoopAudit,DriftAudit}` — composed INSIDE `Apply*`, never its own commit | in |
| 33 | `kvt2_advance.rs:294` | `KvtAdvanceFromSent(KvtAdvancePlan)` | in |
| 34 | `stage_finalize.rs:249` | `FinalizeAck(FinalizePlan)` | in |
| 35 | `inline.rs:576` (9 entry events) | `PreAcquireTerminalise(TerminalisePlan)` | in |
| 36 | `inline.rs:389` (11 entry events, 4 abort the doc) | `RefusalTerminalise(RefusalTerminalisePlan)` | in — **incl. `:913 INLINE_SEND_ERROR`, the P7-R plan** |
| 37 | `inline.rs:831` | `Audit(AuditPlan{site: NoopUnexpected})` | in |
| 38 | `backlog_drain.rs:2493` | `Audit(AuditPlan{site: EscalateNoShift})` | in |
| 39 | `backlog_drain.rs:2513` | `EscalateShiftToManualRecon(EscalatePlan)` | in |

**Reserved (present in code, not reachable from fiscalize; add only with a live producer and only
under these names):** `ApplyNotSubmitted` (row 29) · `KvtAdvanceFromKvt1` (`kvt2_advance.rs:384` —
no `first_kvt1_at` stamp, `from_state='KVT1'`, no `attempt_no` key) · `MacRecoveryClaim` /
`MacRecoveryPersist` (`mac_recovery.rs:411`/`:478` — dead module, §1.3) ·
`NotAcceptedOfflineRewind` (`delivery_reservation.rs:1530`, the arm inside `complete_operator_pending` at `:1342`) · `ResumeCrashedReservation`
(`delivery_reservation.rs:1154` — boot only; CS-5's §3.4 item builds on it).

**Not plans — must be representable as an outcome, never as an absent plan:** every row of A.2,
mapped onto `ApplyOutcome::EmptyCommit(EmptyCommitKind)` (§5.1.1) or, for the apply hold, onto
`ApplyOutcome::Held`.
