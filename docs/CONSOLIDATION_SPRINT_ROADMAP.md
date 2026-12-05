# Architecture Consolidation — Sprint Roadmap (where are we)

**Companion to `docs/ARCHITECTURE_CONSOLIDATION_PLAN.md` (rev 5, LOCKED).** This is the execution
tracker: each sprint has an **exit criterion** so "where are we" = which exits are met. Dual-session:
architect authors the spec + RED-pins, implementer writes test-first. Baseline `origin/main 8ec99ca`.

> **Naming:** these are **Consolidation Sprints CS-0…CS-9** (distinct from the old feature Sprint
> 11/12 numbering). CS-0…CS-8 = the architecture program (~10–17 pw + 1–2 pw tests); CS-9+ = the
> operational layer (§7) + concrete adapters, **estimated separately**.

> **Legend:** ✅ done · 🟡 in progress · 🔴 not started · ⏸ deferred

---

## 📍 WHERE WE ARE NOW: CS-4 (next gate)
**CS-0 through CS-3 are merged.** Verified on `main` at the time of writing: the plan + specs #1/#2
are in `docs/` (CS-0); `rust/prro-domain/` carries the behaviour-neutral domain skeleton (CS-1);
`rust/prro/migrations/032_delivery_reservation.sql` landed the inactive durable state (CS-2); and the
double-issue keystone shipped end-to-end — production D/E at the S7-1 cutover (`224ad46e`) plus the
fuzzer-oracle track (`949d7cc1`), with the recovery follow-ups bd `PRRO_GATE-2nk` (`a049e8b5`,
migration 039), bd `PRRO_GATE-hpc` (`05a9c694`, migration 040) and bd `PRRO_GATE-mcc` (`a918f773`,
adjudicated SUPERSEDED) all closed (CS-3).

**Status 2026-12-05:** **spec #6 is DRAFT rev 14** with its compiled port skeleton
(`docs/superpowers/specs/2026-08-27-spec6-fn-coordinator.md`, `…-spec6-port-skeleton.rs` — 16/16
under `rustc --test` on 1.95.0 — and `…-spec6-port-skeleton.measure.py`, which measures the
skeleton's teeth instead of claiming them). **Audit round 12** ran 2026-12-04 and found the spec
NOT ready to LOCK (3 blockers, 3 majors: `2026-12-04-spec6-audit-round-12.md`); rev 14 is the
response, plus a re-derivation of every matrix row from the consumer of the stage outcome.
Operator decision 2026-12-05 (spec OQ-5): the pre-marker `Conflict → RecomputeOnce` mechanism is
**out of CS-4 and into CS-5**. The spec is still **NOT locked** — the remaining pre-LOCK step is
an audit round **independent of the authoring model lineage** (round 12 and rev 14 were not).
No coordinator code exists yet.

**Next concrete move:** independent audit round 13 and LOCK spec #6, then implement per its §7 —
**CS-4a** scaffolding (engine, 5 ports, reducer family, fakes, the Appendix-A drift scan) →
**CS-4b** twin-DB harness, RED-first → **CS-4c** the flip, routing exactly ONE command
(`fiscalize`) through the coordinator (one wiring commit, zero migrations) → **CS-4d** doc sync.

**Pilot readiness** is tracked in `docs/PILOT_GATE_CHECKLIST.md` (re-verified 2026-12-04); the
operational layer is decomposed below under CS-9+.

---

## CS-0 · Prep — plan on main + foundational specs ✅
- PR `ARCHITECTURE_CONSOLIDATION_PLAN.md` (+ B11 dossier + pilot-gate checklist) onto a clean branch
  off `origin/main`.
- Author **spec #1** (executable transition contract / state model) + **spec #2** (delivery-outcome
  + reservation FSM) with RED-pins, in `docs/superpowers/specs/`.
- Decide the Cargo **workspace layout**.
- **EXIT:** plan on main; specs #1+#2 locked; workspace layout agreed. *(no code behaviour yet)*

## CS-1 · Behaviour-neutral skeleton (steps 1 + 2a) ✅
- Create `prro-domain` (move types + pure rules; **not** `CanonicalIngressEnvelope`); facade
  re-export from `prro`.
- Contract-crate skeletons: `prro-ingress-contract`, `prro-dps-contract`, `prro-fleet-contract`.
- `prro-testkit` (`publish=false`); CI → workspace + feature-matrix.
- **EXIT:** workspace compiles **green**, all existing tests pass **through the facade**, **zero
  behaviour change**.

## CS-2 · Inactive durable state + contract specs (step 2b) ✅
- Land the **INACTIVE** durable-inbox + reservation schema + persistence tests (wired, not on the
  hot path).
- Author **spec #3** (canonical ingress contract + `IdempotencyStrategy`), **#4** (DPS contract +
  binding + cross-protocol invariant), **#5** (fleet lifecycle) — in parallel.
- **EXIT:** schema landed + persistence-tested; contract specs #3–5 locked.

## CS-3 · Double-issue keystone (step 2c — THE semantic PR) ✅
- Typed DPS outcome `NotSubmitted | SubmittedUnknown | ResponseObserved(...)` + reservation FSM
  `ReservedNotStarted → CallStarted → OutcomeObserved`; **eliminate the blind resend**
  (started-call → `SubmittedUnknown`; reconciliation on the original protocol, never resend).
- Separate semantic PR with **new regression evidence** + fuzzer op for the ambiguous-timeout.
- **EXIT:** **double-issue closed** (regression + fuzzer proven); delivery certainty typed
  end-to-end. *(highest-value correctness milestone; valuable independently of the rest)*
- **✅ CLOSED (2026-07-30).** Production D/E landed at the S7-1 cutover (`224ad46e`), and the CS-3
  fuzzer-oracle track merged (`949d7cc1`): an INDEPENDENT delivery-axis model (zero imports of the
  prod classifier), held-witness fence AUTHORITY, crash/replay held-survival, MacReseed guard
  conformance, offline origin-keying, **generative `NotAcceptedOffline`**, a per-op **fence-identity**
  invariant and **RETURN idempotent-replay** teeth — FUZZ_CASES=4096 full suite green, every tooth
  revert-canary-proven. The recovery bugs the fuzzer then surfaced are closed too: bd
  `PRRO_GATE-2nk` (NotAcceptedOffline seed-rewind durability across NC-03 boot — `active_chain_tip`
  projection + `chain_superseded_at`, migration 039, PR #340), bd `PRRO_GATE-hpc` (durable T=112
  non-doc seed witness, migration 040, PR #343), bd `PRRO_GATE-x5o` (fuzzer-model cash reversal on a
  cohort-cancel, PR #344) and bd `PRRO_GATE-mcc` (adjudicated SUPERSEDED with a proof test, PR #342).
- **Tracked follow-ups (NOT CS-3 blockers):** `PRRO_GATE-2ds` (T=112 ambiguous contract — blocked on a
  live capture, RULING 2 §4) → `PRRO_GATE-hpc` is closed but the generative `Replenish` symbol is
  still missing from the fuzzer alphabet; `PRRO_GATE-psv` (dead-cohort sub-chain hardening, P3,
  reachability unproven); `PRRO_GATE-9xl` (full CS-3-vs-documentation reconciliation — CS-3 outgrew
  its spec family).

## CS-4 · The coordinator (spec #6) 🟡 — spec DRAFT rev 14, not locked; no code
- Author **spec #6** (coordinator command-lifecycle + `admission = f(axes)` + anti-god-object
  contract + `TransitionPlan` fencing).
- Implement the **thin** per-FN coordinator: pure-domain oracle for decisions, ports for I/O, no
  own durable state, one uniform command lifecycle. Route the first command (fiscalize) through it.
- **EXIT:** coordinator **unit-testable with FAKE ports**, within its size/complexity budget; one
  command flows through it. *(anti-god-object gate green)*

## CS-5 · Consolidate all transitions (step 4) 🔴
- Move `inline`, `drain`, `probe`, `fleet/admin`, `boot` through the coordinator **one at a time**.
- Split the overloaded `NodeMode` into the orthogonal axes (connectivity / session / holds /
  recovery / shift) → `admission = f(axes)`.
- **Pre-marker recompute** (moved here from CS-4 by operator decision 2026-12-05, spec #6 OQ-5):
  when a family's stage guards stop being the in-tx authority (backstop removal), add
  `Conflict → RecomputeOnce` for it — bounded ≤1, then a typed `Refuse(ConcurrentStateChange)`.
  Per phase it needs a named producer, a zero-write guarantee for the conflicting envelope, a
  disposition for the second conflict, and a harness that reaches it (spec #6 §5.4).
- **EXIT:** the ~8 FSMs are now **one machine**; single-writer is **structurally** enforced (not by
  discipline); the seam-races that broke B11 are gone.

## CS-6 · M+N adapters (step 2d) 🔴
- Migrate `native / maria304 / checkbox / xmlrpc` ingress adapters onto `CanonicalIngressEnvelope`,
  **one at a time**, each behind the **shared contract-suite**.
- DPS `grpc` adapter behind `prro-dps-contract`; `fleet-agent` **advisory-only** skeleton (telemetry
  + alerts, no commands).
- **EXIT:** **M×N→M+N** realized; contract-suite green for every adapter; fleet advisory telemetry live.

## CS-7 · Extract store + decompose giants (steps 5 + 7) 🔴
- Extract `prro-store-sqlite` (after commands stabilize); it applies a whole `TransitionPlan`
  atomically; no raw `SqliteTransaction` leaks out.
- Decompose `boot_phase.rs` (4469) / `backlog_drain.rs` (4096) / `stage_send.rs` (2643); `prro`
  becomes a thin composition root.
- **EXIT:** full crate structure; giant modules split; workspace clean.

## CS-8 · B11 on the new foundation 🔴
- Auto GO-OFFLINE (forward-progress detector, anti-mask counter) + forward-progress-verified return
  + fleet-hold — all **thin**, riding the coordinator + typed delivery.
- **EXIT:** B11 auto-offline + return **fuzzer- and live-proven**. *(offline pilot-gate residual closed)*

## CS-9+ · Operational layer (§7) + hardening — decomposed 2026-12-04 ⏸

Plan §8 declined to size this layer "until §7 is decomposed into its own slices". This is that
decomposition. **Exists / Missing** were read from `main = c7acb402` (evidence in
`docs/PILOT_GATE_CHECKLIST.md`). **Sizes are a first-pass architect estimate in person-weeks —
NOT ratified, NOT a commitment**; they assume the July pace and one engineer per slice.

| Slice | Scope (plan §7 item · checklist rows) | Exists today | Missing | EXIT | Size |
|---|---|---|---|---|---|
| **OP-1** Gate wirings | DF-5 · cert-expiry gate · CodePool-STOP · INV-05/06 | `fiscal_mode` column; `classify_cert_window` (doctor only); typed `CodePoolExhausted` | every enforcing guard; a ruling on INV-05/06 and on CodePool-STOP | each guard refuses fail-closed and is pinned by a canary-proven test | 1–2 |
| **OP-2** Recovery & alerting | §7.7 · DF-4 · Operator-recovery · FN-deregistered | `prro doctor` (detect only); `admin resolve-operator-pending`; Critical audit rows | forensic snapshot; alert sink; bounded repair ops; deregistered classifier; a written "stop selling" rule | an RMR landing produces a snapshot + an alert; every repair op is bounded and audited | 1.5–2.5 |
| **OP-3** Monitoring | §7.10 · Monitoring | `GET /v1/status/:fn` (mode, shift, counters) | health/readiness/metrics; backlog depth; budget remaining; alert classes | the §7.10 signals are scrapeable, off by default | 1–1.5 |
| **OP-4** POS→gateway contract | §7.1 | durable inbox keyed `(fiscal_number, idempotency_key)`; Replay / Conflict | per-request outcome lookup; a pinned replay body | a POS that lost the reply can resolve the outcome without re-fiscalizing | 0.5–1 |
| **OP-5** Time model | §7.2 · FW-15 | injected `Clock` for budgets / auto-Z, with backward-clock clamping (`services/time_budget.rs:52`) | ~15 direct `Utc::now()` sites in `src/services` (three are re-seamed by CS-4a); a clock-skew adversary | no un-seamed clock read on a fiscal path; skew ±N min degrades safely | 0.5–1 |
| **OP-6** Backup / restore / replacement | §7.3 · §7.12 · ACCEPT-Ph9 · Rollback-rehearsal | `VACUUM INTO` backup + retention loop; boot tip-guard; runbook | restore/clone command routed through reconciliation; a rehearsal record | a restore and a rollback are rehearsed end-to-end, never a raw DB swap | 1–1.5 |
| **OP-7** Physical-failure matrix | §7.4 · FW-4 · FW-10 | boot `quick_check` fail-closed; kill-point matrix k1–k9 (in-process) | typed disk-full handling; `kill -9` of the REAL binary at each durable point; WAL damage | the real binary survives the matrix with a clean `invariant_scan` | 1–2 |
| **OP-8** Printing | §7.5 · Printing | `prro_escpos` crate; `prro_escpos_daemon` (separate binary); the gateway does not use either | durable print state distinct from fiscal state; reprint that never re-fiscalizes; the Windows path | accepted-but-unprinted is a recoverable state; reprint is idempotent | 1–2.5 |
| **OP-9** Windows packaging | §7.9 · Windows-install · FW-14 | nightly Windows leg runs the suite (currently RED on one test) | service wrapper; installer; upgrade/uninstall; Rust `INSTALL.md` / `OPERATIONS.md` | ACCEPT-Ph10 passes on a real Windows host; Windows leg green | 1.5–2.5 |
| **OP-10** Installed base / upgrade | §7.9 · §7.12 · FW-12 | sqlx checksum-enforced migrations; per-migration tests | upgrade-from-snapshot-with-data; checksum-tamper; older-binary-vs-newer-DB refusal; a multi-version rehearsal | an upgrade and a refused downgrade are both tested | 1–1.5 |
| **OP-11** Keys & env segregation | §7.8 · Env-segregation · FW-13 · JKS-rotate | `cert_refresher`; secret-leak pins on tracing; test-host allowlist in the live harness only | production-side test/prod split; demo-receipt marker; rotation of the key flagged COMPROMISED in the checklist §6 | a test FN cannot reach a prod endpoint (and vice versa) by construction; the pilot key is clean | 0.5–1 + operator |
| **OP-12** Backlog / drain capacity | §7.11 | drain correctness tests; N=200 fleet soak (fairness, not throughput) | a measured drain rate; a bound on worst-case backlog vs. the legal window | a multi-day backlog is shown to drain inside the window | 0.5–1 |
| **OP-13** Acceptance | plan §8 "final pass" · 24h-auto-Z live · TRIAGE-P3 | live online + offline cycle proven 2026-07-14; mutation baseline 2026-07-14 | real rig (Windows host, printer, network shaper, power-cut); 24h-auto-Z live smoke; fresh mutation + fuzzer pass | the `PILOT_GATE_CHECKLIST.md` verdict can be flipped | 1.5–3 |

**Sum of the slices: ≈ 12–23 person-weeks**, the widest single uncertainty being OP-8 (it depends
on who prints the receipt). Not on the pilot path: **fleet** (§7.6 — `prro-fleet-contract` is a
skeleton with no dependants; OFF for the first pilot) and **reporting read-models** (§7.13).

**Open operator decisions that move this number** (none is decided here):
1. **Who prints?** If the pilot POS prints the receipt itself, OP-8 shrinks to almost nothing.
2. **Pilot minimum vs. full slice.** OP-3, OP-4, OP-5, OP-7, OP-10 and OP-12 each have a thin
   form that may be acceptable for ONE supervised register; that cut is a risk decision.
3. **Must CS-6 and CS-7 precede the pilot?** CS-7 is behaviour-neutral; CS-6 needs only the ingress
   adapter the pilot register actually uses.
4. **The pilot key.** The checklist lists JKS rotation as post-pilot; with real money on a
   production FN that ordering needs an explicit decision.

- **Reporting read-models (plan §7.13):** a derived, rebuildable, off-write-path `document_lines`
  projection (line-item analytics) + the shift/receipt browse read-model → the operator/fleet
  console. Fed from the outbox; reconciles to the signed payload (fuzzer tooth). Not pilot-critical
  (pilot renders lines from the payload); powers the fleet-console moat.
- Concrete adapters (**ЕВПЗ** second DPS protocol; each new ingress protocol) = **local slices**,
  slotted here as demand appears.
- **EXIT:** the **safe-first-physical-register** gate (per `PILOT_GATE_CHECKLIST.md`).

---

## Sizing recap (from plan §8)
Architecture program **CS-0…CS-8 ≈ 10–17 pw** + **1–2 pw** test relocation/CI. Two strong engineers
with a clean zone-split ≈ **8–12 calendar weeks**. CS-9+ (operational layer + concrete adapters) is
estimated **separately** — no single conflated "to physical register" number until §7 is decomposed.

## Critical-path notes
- CS-1 and CS-2 (behaviour-neutral) can overlap with spec authoring.
- **CS-3 (double-issue) is the first real correctness win** and can ship right after CS-2 — it does
  not wait for the coordinator.
- CS-4→CS-5 is the actual "consolidation" (the god-object risk lives here — hold the CS-4 gate).
- CS-8 (B11) only becomes *thin* after CS-3+CS-4+CS-5; do not attempt B11 before them.
