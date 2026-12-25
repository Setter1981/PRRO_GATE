# Mutation testing (FW-1) — the "who tests the tests" gate

Mutation testing perturbs the production code (flip a `<` to `<=`, drop a `?`,
replace a return value…) and checks whether **the test suite catches it**. A
mutant the tests kill = teeth that bite. A **survivor** = a place the code could
be wrong and no test would notice = an actionable teeth-gap. It is the empirical
answer to "are our green tests real, or vacuous?".

Tool: [`cargo-mutants`](https://mutants.rs). Config lives in
`rust/.cargo/mutants.toml` (builds with `--features test-support`, runs via
nextest — matching the CI gate).

## The mutant database (why we don't re-run in rounds)

The whole crate is ~9200 mutants — too many to re-run every change. So the
database under **`docs/mutation/baseline/`** is committed and consulted:

| file | what |
|---|---|
| `survivors.txt` | mutants **no test kills** — the teeth-gaps to close |
| `outcomes.json` | every mutant + its verdict (full machine-readable record) |
| `mutants.json`  | the mutant catalog |

Two tiers, driven by `scripts/mutation/run.sh`:

- **`full`** — the whole crate. Slow; run on a rented server (see below). It
  **refreshes** the committed baseline. Rare (once, then periodically).
- **`diff`** *(default)* — only mutants in `git diff origin/main` via
  `cargo mutants --in-diff`. Fast; each change tests only its own new/changed
  code. **Unchanged code is never re-mutated** — its mutants were already killed
  and the code didn't change. This is how we avoid "running them in rounds".
- **`file:<path>`** — one module, e.g. `file:services/write_path/error_routing.rs`.

`run.sh` diffs the run against the baseline and reports:
- 🔴 **NEW survivors** — uncaught mutants in changed code → add teeth (gate: exit 1).
- 🟢 **CLOSED** — a former survivor now killed (teeth added) or code removed.
  ⚠️ **Only meaningful in `full` mode.** In `diff` mode this is
  `comm -13 <this run's survivors> <baseline>`, so it lists every baseline entry
  *outside the diff* — mutants that were never tested — as "closed". The verdict
  itself is unaffected and the baseline is only rewritten by `full`, but do not
  prune `survivors.txt` from that list (bd `PRRO_GATE-a0d`).

### Refusals — why the gate exits non-zero without a survivor

The gate was VACUOUS and fail-OPEN for three weeks (bd `PRRO_GATE-1rw`): it derived its
verdict from an empty `missed.txt` and never asked WHY that file was empty. Each refusal
below is a way "empty" happened while nothing was tested, and each has a tooth in
`run_teeth.sh`:

| exit | refusal |
|------|---------|
| 1 | a NEW survivor vs the baseline — the ratchet, the only *finding* in this table |
| 2 | diff paths went repo-relative again (`--relative` dropped) — `--in-diff` would match nothing |
| 3 | the unmutated baseline failed, or mutants were found and none tested |
| 4 | cargo-mutants died before writing `outcomes.json` |
| 5 | **zero mutants, and the mechanism could not be proven live** |

Exit 5 is the last hole closed. A zero CAN be legitimate — a comment-only diff mutates
nothing — so it is not fatal by itself. Instead the gate synthesises a one-line diff at a
mutant cargo-mutants can enumerate *right now* and feeds it back through the same
`--in-diff` path: that diff is known-good by construction, so if it matches nothing, the
zero is the mechanism rather than the change, and the gate refuses. Costs ~1.3 s, and only
on the zero path.

### Per-mutant test selection (`diff` mode, bd `PRRO_GATE-a0d`)

Running the whole `prro` suite (~270 test targets, half of its test time in
`invariant_fuzzer`) for every mutant made a PR cost 40–60 minutes of CI and dozens of
legs. So in `diff` mode each mutant first runs only the test targets that **can execute
its code**, chosen by `scripts/mutation/select_tests.py`:

- the item that holds the mutated line (a fn, or the type / trait an `impl` header names —
  a method only runs on a value of that type or through that trait), plus every item that
  may enter it, transitively: one whose code names it **and** whose file can reach its
  module by path (`module::name`, `use …::module::{name}`, a glob, a `pub use`
  re-exporter) or lives inside that module;
- then every test target whose sources (with their `mod`s, `#[path]`s, `include!`s and
  trybuild fixtures) name one of those items the same way — plus `--lib` and `--bins`
  always, every target that spawns the binary when `main.rs` is reached, and every target
  that reads the mutated file's source text or walks the source tree.

**Why it is a superset**: mutated code runs only if its item is entered; a free item is
entered only by naming it through its module's path; a method or trait impl only on a value
of a type its header names (or through a trait it names), and such a value only exists
where the type is named or flows out of an item that names it — which is in the closure by
the same rule. Details and the full argument: the header of `select_tests.py`.

**Why the verdict cannot change even if that argument has a hole**: every mutant the
selected targets did **not** kill (missed *or* timed out) is re-run on the **full suite**,
and that verdict is the one that counts. A kill by a subset of the suite is a kill by the
suite, so the final caught / missed sets are exactly the full suite's. A hole in the rule
costs a re-run and prints `selection gap: <mutant>` (a `::warning::` in CI) — that line is
the rule's ongoing validation; if it ever shows up, the rule is missing an edge. The gate
also refuses (exit 6) when cargo-mutants reports verdicts for a different set of mutants
than it was given, and falls back to the full suite for every mutant when the analysis
cannot run.

A leg makes at most four cargo-mutants runs, each with its own unmutated baseline: the
mutants whose selection excludes the fuzzer (run on the union of those selections), those
whose selection includes it (likewise), those with no usable selection (full suite), and
the full-suite re-run of the survivors.

**Force the full suite for every mutant**: `MUTATION_SELECT=0 scripts/mutation/run.sh diff`
(in CI: set `MUTATION_SELECT: 0` on the `mutation-shard` step). To see what a mutant or a
file would select: `python3 scripts/mutation/select_tests.py targets --crate rust/prro
'prro/src/admin_ui/html.rs:13:5: …'` (from the repo root; a bare `prro/src/x.rs` asks for
the whole file).

### A repeat round (CI, pull requests only)

A round is up to 100 legs. When it ends with one new survivor and the fix is one added test,
the next push does not test again what already passed: **the legs that passed are carried
over**, only the others run. A leg passed when its job concluded `success` in that round, or
was itself carried over into it; a failed, cancelled or missing leg always runs again — also
one that failed only on a survivor accepted since.

Every round of a pull request leaves a record, the artifact `mutation-round`
(`{"key", "head_sha", "legs", "passed"}`), after a failed or cancelled round too. The next
round takes the newest completed run of the branch that has one, and carries legs over only
when **all** of this holds:

- the round's **key** is the same: the diff given to `--in-diff`, the mutant list in order, the
  number of legs, `PER_SHARD`, the cargo-mutants version, every file under `scripts/mutation/`,
  `rust/.cargo/mutants.toml`, the workflow file — and the commit of the base branch the pull
  request is merged into. CI tests the merged tree, so **when `main` moves between two pushes
  the round is full**: the mutants may be the same while the tests under them are not;
- the previous round's head is an ancestor of this one (the branch was not rewritten);
- since that head the branch changed only: `docs/**` and `CLAUDE.md` (in `survivors.txt` lines
  may only be added), and `rust/<crate>/tests/**` with lines only added, none of them in a `.rs`
  file containing `ignore`, `cfg(`, `should_panic`, `return`, `/*` (it comments out the tests
  below it) or `#![` (an attribute of the whole file). These are matched as plain text, in a
  comment or a name too. A binary file, a rename, or any other path (source, a migration,
  `Cargo.lock`, a script, a workflow) makes the round full;
- nobody asked for a full round.

**To force a full round**: put the label `mutation-full` on the pull request *before* the push
(a label added later is not seen by a run that has started, nor by its re-run), or write
`[mutation-full]` in the head commit's message.

**Any doubt is a full round.** When GitHub cannot be asked, or the record is missing or
unreadable, all legs run; the plan never fails because of the carry-over.

The summary of the `mutation plan` job says for every round: full, carried over, or all legs
carried over; how many legs were carried over and how many run; the previous run and its head;
the reason (for a full round: the condition that failed and the path); the key. Its log lists the
key's parts, so two rounds' logs show which part differed. When every leg was carried over no
shard job runs, and `mutation diff-gate` passes only because the plan says exactly that.

The rules are in `scripts/mutation/carry_over.py` (no network, no git), what they are fed in
`carry_over_ci.sh`, their teeth in `carry_over_teeth.py`, run by `run_teeth.sh`.

## How to run

```bash
# incremental (default) — fast, only your diff vs main:
scripts/mutation/run.sh diff

# one module:
scripts/mutation/run.sh file:services/cash_ledger.rs

# whole crate (needs a beefy box — refreshes the baseline):
scripts/mutation/run.sh full 40
```

### Full run on a rented server

📖 **Read [`RUNBOOK-rented-box.md`](RUNBOOK-rented-box.md) before the first run.**
It carries the measured settings and three traps that each cost real box-hours.

Recommended: **Hetzner Cloud CCX63** (48 vCPU / 192 GB / 960 GB, hourly, **not
spot → no interruptions**, ~€0.7/h).

```bash
# on the fresh Ubuntu VM (as root):
REF=main JOBS=64 SCOPE=full bash scripts/mutation/bootstrap-vm.sh
# → installs rust + cargo-mutants + nextest + mold + sccache, clones, runs,
#   refreshes docs/mutation/baseline/. scp the baseline back + commit. Delete VM.
```

`bootstrap-vm.sh` needs **zero secrets** — the suite uses the DetCrypto stub and
in-memory SQLite; no JKS password / live DPS / keys ever reach the box.

Two corrections to what this section used to claim, both measured 2026-08-02:

- **A fresh VM does *not* free you from the shared `target-dir`.** `run.sh` itself
  exports `CARGO_TARGET_DIR="$ROOT/rust/target-mutants"` unconditionally, on every
  machine — and because that path is *inside* the tree and is not named `target`,
  `cargo-mutants` copies the whole build directory into every job (~40 GB each; at
  `JOBS=24` that fills a 902 GB disk). Move it outside the tree first — runbook §5.
- **`JOBS=40` is not the sweet spot and `8-12 h ≈ €7-9` is optimistic.** Measured
  throughput at `-j64` was 6× that of `-j24`; the whole crate is **10 548** mutants
  (not ~9200), and per-mutant cost is dominated by running the entire 2375-test
  suite. Re-measure per run — runbook §4 and §6.

## History / seed

- **error_routing.rs** (2026-07-13, scoped pilot on WSL): 27 mutants, 23 caught,
  4 unviable, **0 survived** (100 % kill-rate — the S3 reject corpus + byzantine +
  routing tests catch every viable mutation). First clean baseline entry.

The full-crate baseline was seeded by the first server run.
