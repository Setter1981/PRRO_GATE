# Spec #6 — audit round 12 (2026-12-04)

**Subject:** `2026-08-27-spec6-fn-coordinator.md` (DRAFT rev 13) and its companion
`2026-08-27-spec6-port-skeleton.rs`, as merged in `06c9ec74`. Code baseline: `main = 83fda131`
(no change under `rust/prro/src` since the spec's own baseline `4074ed96`).

**Verdict: NOT ready to LOCK.** Three blockers, three majors. None needs a redesign — the model
(one write door, phase-keyed matrix, sealed capability flow) held up. What failed is (1) two
matrix rows that contradict the live path, (2) a normative body that did not absorb rev 13's own
fixes, and (3) teeth claims about the artifact that measurement does not support.

**Independence caveat.** The spec says "Audit: external, via operator conduit". This round was
run by the same model lineage that authored the spec. It is decorrelated by method (mechanical
citation check, mutation, compile probes) but not by reviewer. Whether it counts as round 12 is
the operator's call.

---

## 1. Method and coverage

| pass | what | result |
|---|---|---|
| Citation grounding | every `file:line` in the spec body and Appendix A, 751 entries on 7 sheets, each opened in the code | 2 false, 4 distinct off-by-line, 2 unclear (resolved by hand, §5) |
| Matrix mutation | each of the 44 `Some(C::…)` cells of `matrix()`: delete, and swap the continuation | delete: 18 killed / **26 survive**; swap: 12 killed / **32 survive** |
| Executor mutation | 21 hand-written mutations of the lanes, `resolve()`, `store_err_disposition`, the coherence gate | 8 killed / **13 survive** |
| Compile probes | fabricate / clone / use-after-move of the sealed values; lease drop | clone, double-consume, guard drop fail to compile; **fabrication compiles** |
| Semantic read | matrix rows for P6/P8/P9 against `inline.rs` + `inline_map.rs` | 2 rows wrong (B1, B2) |

Not examined: the §7.2 harness design beyond its citations; Appendix A.3's completeness (only
its anchors were checked); the changelog for revisions 1–11.

Mutations ran on scratch copies; the repository copy of the skeleton was never edited. Recipe:
replace one cell / statement, `rustc --edition 2021 --test <copy> -A warnings`, run the binary;
"survive" = compiles and 12/12 pass.

---

## 2. Blockers

### B1 — P6 `SendStateConflict` / `SendDocumentMissing` are not refusals in the live path

Spec rows (§5.1.3, lines 864–865): `SendStateConflict` → "terminal — the ER case"; the other
four kinds → "terminal refusal + `RefusalTerminalise`". Skeleton `matrix()` maps all five to
`ThenRefusalTerminalise`, and `run_send_lane` then terminalises with `abort_dangling: true`.

Live code:

- `stage_send.rs:1899` / `:1908-1909` return `Ok(StageSendOutcome::DocumentMissing)` /
  `Ok(StageSendOutcome::StateConflict { observed })`.
- `inline_map.rs:438-441` classify both as `SendDisposition::ResolveReplay` — documented at
  `:406-413` as "the send-stage analog of `WorkerProcessResult::Noop` — NOT a send failure".
- `inline.rs:979-1015`: `resolve_against_ledger`, then three outcomes: `Ok(outcome)` (a doc at
  `Sent`/`Kvt1`/`Kvt2`/`ErrorRetryable` answers success-shaped, `:196-205`); a terminal ledger
  verdict ⇒ `terminalise_inbox(.., "INLINE_RESOLVE_TERMINAL")`; unknown truth ⇒ **no write**,
  the lease is left `PROCESSING` on purpose ("never a false REJECTED").

So the R6-12 case itself (an `ERROR_RETRYABLE` doc reaching P6) answers from the ledger today;
the matrix would mark its inbox `REJECTED`. This is the same defect class as rev 13's finding #7
(`PreAcquireNotNew`), one stage later. Appendix A row 36 already lists `:995
INLINE_RESOLVE_TERMINAL` as an entry point, but no matrix row reaches it.

The other three kinds are correct in shape: `SignedArtifactMissing`, `OfflineDocRoutedOnline`
and `EnvelopeBuildFailed` become `Err` (`stage_send.rs:1900-1907`) and reach `inline.rs:913`.
(The skeleton's literal for them is `INLINE_SEND_REJECT`; the live event is `INLINE_SEND_ERROR`.)

**Fix:** `SendStateConflict | SendDocumentMissing` → `ResolveAgainstLedger`, with the
conditional `INLINE_RESOLVE_TERMINAL` terminalise stated as part of that continuation.

### B2 — `ApplyErrorRetryable + Applied` does not terminalise the inbox

Spec row (line 874, changelog #10): `ApplyRejectedPreSent | ApplyErrorRetryable` + `Applied` →
`ThenRefusalTerminalise`, citing `inline.rs:924-953`. That range is the `SendDisposition::Reject`
arm only.

Live code: `inline_map.rs:431-432` — `Rejected` ⇒ `Reject`, **`ErrorRetryable` ⇒ `InProgress`**.
The `InProgress` arm (`inline.rs:955-978`) returns `Ok(FiscalOutcome)` — the client's
`202 IN_PROGRESS` — and writes nothing. Following the matrix would reject a receipt that today
is reported in progress.

The same arm is where a held transient lands (`ApplyHeldTransient + Held`). The spec text for
that row ("terminal-for-now") is acceptable, but the skeleton names the continuation
`TerminalRefusal`; the closed `Continuation` set has no value for "success-shaped, in progress".

**Fix:** split row 874; give `ApplyErrorRetryable` and `ApplyHeldTransient` an in-progress
continuation; keep `ThenRefusalTerminalise` for `ApplyRejectedPreSent` only.

### B3 — the normative body does not contain rev 13's own changes

The spec declares each of these "the ONE declaration" / "this is the type". LOCK would freeze
text that contradicts the changelog and the skeleton:

| where | body says | changelog / skeleton say |
|---|---|---|
| §5.1 `TransitionPlanV1` (line 602-637) | 24 variants, no `ApplyHeldTransient` | matrix row 875 uses it; `PlanKind` has 25. No payload struct in §5.1.2, no A.5 row. "24" repeated at spec:1162 and in the skeleton's `PlanKind` doc |
| §5.1.1 `EmptyCommitKind` (line 734-752) | header "Twenty arms", **14 declared** | the six `SignPin*` kinds exist only in row 856 and the skeleton |
| §5.1.1a `StoreErrDisposition` (line 765-780) | two values; "Everything else ⇒ `FailLoud`" | three values; changelog #4: `FailLoud` "would have left an inbox row resting `PROCESSING` forever" |
| §6.1 `SubmitRefusedEvent` | one variant; `submit_authorized` returns `SubmitRefusal`; "zero-I/O engine echo checks first" | two variants; returns `SubmitRefusedEvent`; `submit_authorized` has no echo check |

The third row is the dangerous one: an implementer following §5.1.1a implements the behaviour
the changelog records as a defect.

---

## 3. Majors

### M1 — the artifact's teeth claims do not hold as measured

Claims: spec:1170 "delete a mapped arm ⇒ the corresponding directed test REDs"; changelog:
"the matrix is now CONSUMED by the executor", "#6 `resolve` REFUSES a breach", "#3 both public
lanes take the lease".

Measured (12/12 green in every case below):

- 26 of 44 matrix cells can be deleted; 32 of 44 survive a continuation swap. Survivors include
  `(P8Record, Conflict)`, every P9 cell, every P1/P2/P4 cell, both P10c cells, the six sign-pin
  kinds, and `(P9Apply, ApplyHeldTransient, Held)` — the only cell of that plan, which shows
  `compile_guards_cover_every_variant` does not list it.
- Dropping the mandatory terminalise after a pre-marker refusal.
- Ignoring the matrix on P8 (`continuation` hard-coded) and on the pre-marker refusal lane.
- Removing the `InvariantBreach` refusal from `resolve()`; mapping an unmapped triple to
  `Advance`.
- Removing the lease check from `run_sign_defect_abort_lane`.
- Removing the envelope-hash check, and separately the binding check, from the coherence gate.
- Three of four groups in `store_err_disposition`.
- Changing the post-marker terminalise's `abort_dangling` to `true`, or its event name.

Cause: `FakeStore` always commits the send intent and always answers `Applied`, so no test
drives `PreMarkerRefused`, `PreMarkerConflict`, a P8 conflict or a breach; most cells are read
only by tests that assert `matrix()` directly, and only for a subset.

Killed, as claimed: skipping the terminalise on a wire refusal or an incoherent receipt, the
send-lane lease check, the document check of the coherence gate, `SignDefectAbort → FailLoud`,
dropping the terminalise in the abort lane.

### M2 — the sealed values are sealed per crate, not per module

`AttemptObservationFacts`, `AuthorizedSubmission` and `UnobservedStartedFacts` are declared at
the skeleton's crate root. Private fields are visible to every descendant module, so a sibling
module compiles all three of: fabricating `AttemptObservationFacts` into a `Record` plan with no
wire call, fabricating `AuthorizedSubmission`, fabricating a `SubmitRefusedEvent`. §6.1 states
"PRIVATE module; the only constructors of the sealed values" and R6-8 expects fabrication to
fail to compile. In this layout the executor and the reducer could mint authority.

Holds: `clone()` is rejected, a second `into_cas_tuple()` is E0382, and
`mint; drop(guard); use` is E0505. (A token can still be minted from any borrow with any FN —
the spec already states that limit.)

**Fix:** define the three types inside `mod delivery` and re-export them; add the sibling-module
fabrication as a compile-fail probe.

### M3 — the conflict story is internally inconsistent

- **P8 stale authority.** §3.1 (P8 row) and §5.4 say "benign drop"; matrix row 872 says "NOT a
  benign drop" (hard error → terminalise).
- **Post-marker `Conflict`.** Row 868 says "*(any)* → `PostMarkerResolutionOwned`"; row 872 maps
  P8 to `ThenRefusalTerminalise`; the skeleton maps P9 to `BenignDrop`. The skeleton's only
  `PostMarkerResolutionOwned` cell is `(P6Committed, SendIntent, Conflict)`, and no code path
  passes `Phase::P6Committed` to `apply` — the cell is unreachable.
- **`RecomputeOnce`.** The live fiscalize path has no recompute anywhere, and the spec names no
  live producer of `Conflict` at P1/P2/P6-pre: a doc-state mismatch is
  `EmptyCommit(SendStateConflict)`, and an SQL `RAISE(ABORT)` is a store `Err`. These cells are
  either dead or a behaviour change inside a behaviour-neutral slice; the spec should say which.
- **Spec table ≠ `matrix()`.** The skeleton has cells with no spec row (`AcquireProceed`/P2/P9 +
  `Conflict`), while the spec says an absent triple is an `InvariantBreach` and that `matrix()`
  is "the executable copy". `AcquireProceed + Conflict` is mapped, `AcquireResume + Conflict`
  and P1′ are not, though §5.4 lists P1′.
- **Who runs the second commit.** `ThenRefusalTerminalise` is executed in-lane for a pre-marker
  refusal but only returned for `(P8Record, Conflict)`.

---

## 4. Minor

- Row 867 cites `inline.rs:942/944` for `SignerRefused`. Those lines are the shift-class branch
  (escalate, then `INLINE_Z_SHIFT_REJECT`); the non-shift terminalise is `:951`. The row should
  mention the shift-class escalation the way row 874 does.
- R6-15 is referenced (lines 971, 1141) and never defined in §9.
- "all ten live `NotNew` sites" (row 884, changelog #7): there are nine
  (`inline.rs:688/710/819/1801/1818/1877/1894/1916/1936`).
- §7.2 "37 occurrences" of `DEFAULT (CURRENT_TIMESTAMP)` in `001_baseline.sql`: 37 is every
  mention of `CURRENT_TIMESTAMP`; 31 are defaults.
- Stale text: "passes its three tests" (line 364); test name `wrong_fn_lease_is_rejected`
  (lines 451, 1131; actual: `wrong_fn_lease_is_a_typed_refusal_with_zero_writes`);
  `FnLeaseProof<'a, 'g>` vs the skeleton's `<'a, 'g, G>`; F-begin row `Applied(Terminalised)*`
  vs `AppliedFacts::BeginMinted`.
- §3.1 table: rows P3-abort-a, P3-abort-b and P7-R have six cells for seven columns.
- "The skeleton carries the subset verbatim": it does not (struct variants instead of payload
  structs, `SendIntentFacts` without `expected_doc_state`, one-field `HeldFacts`).

---

## 5. Citation grounding detail

751 entries; all others match the cited line.

| verdict | spec line | citation | actual |
|---|---|---|---|
| false | 1240 (A.1 row 21) | `stage_offline_ack.rs` "6 callsites: `:215 :227 :267 :279 :356 :380`" | 7 — `:255` is missing |
| false | 1289 | `shifts.rs:317 transition` listed among "pool-bound autocommit siblings" | takes `&mut WriteTxConn` (tx-bound); the rest of the claim holds |
| off-by | 674, 1422 (+A.1) | `stage_send.rs:826` | the quoted sentence is at `:829-830` |
| off-by | 1257, 1372 | `inline.rs:838` (`tracing::error!`) | `:844` |
| off-by | 1277 | `001_baseline.sql:597` (`ux_fd_fn_zrn`) | baseline `:378`; live copy `031:173` |
| off-by | 1436 | `delivery_reservation.rs:1342` as the rewind | `:1342` is the enclosing fn; the arm is `:1530` |
| resolved | 840, 880 | `inline.rs:1104` for finalize drift | correct via `kvt2_advance.rs:235-250` |

---

## 6. What a rev 14 needs before LOCK

1. Correct rows 864/865 and 874 (B1, B2); add the in-progress continuation.
2. Bring §5.1, §5.1.1, §5.1.1a, §5.1.2, §6.1 and A.5 in line with rev 13 (B3).
3. Resolve M3: one statement per phase of what produces `Conflict` and what follows.
4. In the skeleton: move the sealed types into `delivery`; make `FakeStore` scriptable; drive
   the pre-marker refusal, pre-marker conflict, P8 conflict and breach paths; then re-run the
   two mutation passes and state the measured survivor count instead of a claim.
5. Fix the §4–§5 items.

Rows 864/865/874 were found by reading the consumer of each stage outcome, not the stage. The
remaining rows (P1, P2, P4, P5, P10) were checked against their citations but not re-derived
from `inline.rs` in the same way; a rev 14 should do that for every row.

---

## Addendum (2026-12-05) — the row re-derivation, and what rev 14 did with each finding

§6 ended by saying the rows outside P6/P9 had been checked against their citations but not
re-derived from the consumer. That was done next, by the same method (two read-only agents
tabulated the consumer arms; every row below that changes the spec was then re-read by hand at
the cited lines). **Same model lineage as the spec's author — this is not the independent round.**

Row numbers are rev 13 line numbers of §5.1.3.

| rev 13 row | verdict | what the consumer does | rev 14 |
|---|---|---|---|
| 847, 849, 850, 851 | match | — | unchanged (cites added) |
| 848 `AcquireNoop` | match, incomplete | the `Noop` arm first writes the best-effort Critical `INLINE_NOOP_UNEXPECTED` (`inline.rs:825-850`) | stated |
| 852 loser `Noop` | **wrong detail** | "no audit" is true of the stage, false of the command: the same consumer arm audits every `Noop` | corrected |
| 853, 854 F-begin | match, incomplete | insert `Err` propagates with `?` (`:1700-1702`); a nested result other than `OFFLINE_LOCAL_ACK` is the same 503 (`:1754-1760`); the parent's inbox row stays `NEW` | stated; disposition `Propagate` |
| 855, 859 | match | — | unchanged |
| 856 pin refusals | match | event is `INLINE_SIGN_FAIL` (`:861-867`) | event named |
| 858 `SignPersistCasNotApplied` | **wrong detail** | the CAS is `PREPARED→SIGNED`; a miss means the doc is NOT `PREPARED`, so "aborts the dangling `PREPARED` doc" cannot be the general case | corrected |
| 860 offline ack | **omission** | the inbox row is not written in-command: `mark_done_tx` has two callers (`stage_finalize.rs:307`, `inbox_reaper.rs:205`), neither on this lane | stated |
| 861, 862 | match, incomplete | a store `Err` in the offline ack surfaces as `INLINE_DISPATCH_ERROR`, not `INLINE_OFFLINE_REFUSED` | §5.1.1a |
| 864, 865 | **B1** | `ResolveReplay` | new continuation; the other three kinds stay refusals |
| 866, 868 | **M3** | no producer | deleted |
| 867 signer refused | **omission** | routed through the same `Reject` arm as a DPS reject ⇒ `INLINE_SEND_REJECT` (`:951`); the shift-class branch is not expected because the guard bypasses shift-class docs (`signer_guard.rs:202-204`) | corrected |
| 871, 873 | match | — | unchanged |
| 872 P8 `Conflict` | match, incomplete | the record envelope rolls back; the terminalise runs in the same lane | stated; the skeleton now runs it in-lane |
| 874 | **B2** | `InProgress` for `ApplyErrorRetryable` | split; new continuation `AnswerInProgress` |
| 875 `Held` | **omission** | the apply tx rolls back, the STOP was written by `Record`, the inbox stays `PROCESSING`, the answer is 202 | corrected |
| 876 `ApplyStaleGeneration` | **wrong** | `stage_send.rs:1992-1993` is `Ok(_) => {}`: the consumer never reads `applied`; the command continues on the record-time decision | "terminal, benign" replaced by "same continuation as `Applied` for that plan" |
| 877–880, 882, 883 | match | a store `Err` at P10b/P10c is resolve-and-conditionally-terminalise (`:1113-1143`), at PZ-1a the pre-acquire terminalise (`:1880-1896`) | §5.1.1a rewritten |
| 884 | off-by-one | nine `NotNew` sites, not ten | corrected |
| 885 | **omission** | a terminalise that aborted a shift-class doc is followed by a best-effort escalation outside the envelope (`:488-490`) | stated as a tail |
| 886 escalation `Conflict` | **wrong** | no producer: already-RMR is a pre-read short-circuit (`backlog_drain.rs:2467-2470`), a non-`Applied` CAS is an `Err` | row deleted |
| — (no row) | **gap** | P10a `online_confirm`: `Hold` ⇒ 202 `SENT`, `Drift` ⇒ `INLINE_CONFIRM_DRIFT` | new §5.1.3a |

Two findings are not rows:

- **`StoreErrDisposition`** (rev 13 §5.1.1a and the skeleton) was wrong for KVT/finalize (it
  named `inline.rs:1124` — the CONDITIONAL terminalise — as mandatory), for the F-begin insert,
  and for the acquire plans; and the skeleton's send lane did not consult it at all. Rev 14: five
  values, keyed on the phase, pinned by double entry and by two lane tests.
- **`RefusalTerminalisePlan.abort_dangling`** predicted what the store would find. The live sweep
  is unconditional (`inline.rs:408-411`). Rev 14 removes the field and reports the sweep's result
  in `AppliedFacts::Terminalised`.

### Finding → fix

| finding | rev 14 |
|---|---|
| B1 | matrix rows + `ResolveReplay`; test `pre_marker_replay_kinds_are_not_refusals`; executor mutant E02 |
| B2 | matrix rows + `AnswerInProgress`; pinned by double entry only (no P9 lane in the artifact) |
| B3 | §5.1 (25 variants), §5.1.1 (20 kinds), §5.1.1a, §5.1.2, §6.1, A.5 rewritten from the artifact |
| M1 | scriptable `FakeStore`; lanes branch on the matrix value; golden table + full sweep; `…port-skeleton.measure.py` |
| M2 | sealed types defined inside private `mod delivery`; probes S01-S03 |
| M3 | `RecomputeOnce` / `PostMarkerResolutionOwned` / `BenignDrop` / `P6Committed` removed; §5.4 rewritten; **OQ-5** opened, then resolved by the operator 2026-12-05: recompute is a CS-5 item |
| §4, §5 minors | fixed in place |

### Measured after the fix (`python3 docs/superpowers/specs/2026-08-27-spec6-port-skeleton.measure.py`, rustc 1.95.0)

| pass | round 12 (rev 13) | rev 14 | rev 14, double-entry tests skipped |
|---|---|---|---|
| baseline | 12/12 | 16/16, debug and `-O`, 0 warnings | — |
| delete a matrix cell | 26 of 44 survive | 0 of 62 survive | 51 of 62 survive |
| swap a continuation | 32 of 44 survive | 0 of 62 survive | 51 of 62 survive |
| swap a store-`Err` disposition | not measured | 0 of 12 survive | 10 of 12 survive |
| executor mutations | 13 of 21 survive | 0 of 31 survive | 0 of 31 survive |
| fabricate a sealed value from a sibling module | compiles | E0451 (×3) | — |

The last column is the honest size of the artifact's behavioural teeth: it implements two lanes,
so 51 cells are held only by a second copy of the table. A double-entry test catches a typo and
an unreviewed edit; it does not catch a cell that is wrong in both copies — which is exactly how
B1 and B2 survived eleven rounds. Those cells get behavioural pins from the CS-4b twin-DB
harness, not from this artifact.

### Not examined in this pass

- §4.2's refusal table against the pre-mint gates and `BuildReject` (`inline.rs:695-712`,
  `:769/:778`); the §7.2 harness design; Appendix A.3 for completeness; changelogs of revs 7-11.
- Whether an offline-origin `Rejected` can reach the `Reject` arm.
- `inline.rs:1072-1073` and `:1099` carry a comment saying the inline lane is
  "UnimplementedWritePath-bound in prod". That comment is STALE: `runtime/supervisor.rs:249-263`
  binds the inline write path and pins it (a downgrade to `UnimplementedWritePath` "is a code
  revert" and fails the DI pin). The matrix describes a live lane. Comment hygiene only — not
  fixed here (hot zone, out of scope for a docs change).

### Status after rev 14

Not locked. **OQ-5 is resolved** (operator, 2026-12-05): recompute moves to CS-5 — spec §10.
Still open: an audit round by a reviewer independent of the authoring model lineage.
