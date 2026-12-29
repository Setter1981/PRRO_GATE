#!/usr/bin/env bash
# ─────────────────────────────────────────────────────────────────────────────
# Mutation-testing runner + baseline diff (FW-1).
#
# The "mutant database" is the committed baseline under docs/mutation/baseline/:
#   survivors.txt  — the mutants NO test kills (the actionable teeth-gaps)
#   outcomes.json  — every mutant + its verdict (the full machine-readable record)
#   mutants.json   — the mutant catalog
#
# Two tiers so we never re-run the whole crate "in rounds":
#   full          — whole crate; REFRESHES the committed baseline (rare, on a server)
#   diff          — only mutants in `git diff origin/main` (fast, per-change, default)
#   file:<path>   — one module under prro/src/ (e.g. file:services/write_path/error_routing.rs)
#   plan          — print `mutants=<N>` for the diff and run nothing (CI sizes its matrix from it)
#
# Usage:
#   scripts/mutation/run.sh [full|diff|plan|file:<path>] [JOBS]
#
# Environment (mode `diff` / `plan`):
#   MUTATION_BASE   the ref to diff against (default `origin/main`). CI pins it to the PR's
#                   base sha so every leg of one run slices the SAME diff.
#   MUTATION_SHARD  `k/n`, 0 <= k < n — test only shard k of n (bd PRRO_GATE-a0d). The gate's
#                   cost is (mutants x whole suite); one job cannot fit it in a CI time
#                   budget, n parallel legs can. Every leg applies the same baseline ratchet,
#                   and the CI check that is REQUIRED passes only if ALL legs passed.
#   MUTATION_PLAN_DIR  (mode `plan`) an absolute folder to leave the diff, the mutant list and
#                   the tool's version in — what the CI round's key is made of (carry_over.py).
#
# Exit non-zero if there are NEW survivors vs the baseline (usable as a gate).
# cargo-mutants inherits rust/.cargo/mutants.toml (--features test-support + nextest).
# ─────────────────────────────────────────────────────────────────────────────
set -euo pipefail

ROOT="$(git rev-parse --show-toplevel)"
cd "$ROOT/rust"

# cargo-mutants 27.1.0 COLOURS the mutant names it lists when CARGO_TERM_COLOR=always —
# which GitHub Actions sets. ESC sequences inside the names meant that pinning a run by
# those names (`--re ^name$`) matched nothing: "No mutants to filter", no outcomes.json,
# every leg of #468 failed closed (2026-12-11). Names are data here, never decoration.
export CARGO_TERM_COLOR=never

MODE="${1:-diff}"
JOBS="${2:-$(nproc)}"
BASE="$ROOT/docs/mutation/baseline"
OUT="mutants.out"

command -v cargo-mutants >/dev/null 2>&1 || {
  echo "cargo-mutants not installed — run: cargo install cargo-mutants --locked" >&2
  exit 127
}

# ── ISOLATE the build directory (bd PRRO_GATE-9g5, P1) ──────────────────────
#
# cargo-mutants tests each mutant by applying it to a COPY of the tree and
# BUILDING it. With a shared `CARGO_TARGET_DIR` — which this project uses — those
# builds land next to everything else, and the next ordinary `cargo nextest run`
# links against whatever mutant was compiled last.
#
# That was caught red-handed on 2026-08-01: after a gate run, a directed fuzzer
# tooth reported `model granted=false but real outcome was Replenished` — the
# production guard had not fired, because the linked `prro` WAS one of the
# mutants. The suite was faithfully reporting a real divergence against MUTATED
# production code.
#
# This is nastier than it sounds, and it is why the gate owns the isolation
# rather than trusting the caller's environment: the symptom is not obviously
# bogus. It fails exactly the test covering the code you just wrote, with a
# plausible message — and it can equally go GREEN against a mutant and be read as
# verification. A local "all tests pass" taken after a mutation run means nothing
# unless the target dir is known clean.
#
# The secondary cost of sharing was baked paths: `env!("CARGO_MANIFEST_DIR")` is
# resolved at compile time, so binaries built in the copy carry its temp path and
# every repo-reading test later fails `NotFound`.
export CARGO_TARGET_DIR="$ROOT/rust/target-mutants"

# ── And keep the SCRATCH off the RAM disk (same ticket, second half) ─────────
#
# cargo-mutants copies the whole tree into `$TMPDIR` per run, and the tests it
# then drives create a per-case SQLite database each. This project's dev boxes
# deliberately put `TMPDIR` on a tmpfs for test speed — which is fine for a
# 3-minute suite and catastrophic for a run that copies the tree and executes
# 2000+ temp-DB tests per mutant.
#
# Observed 2026-08-01: `/dev/shm` (3.6 GB) hit 100% with ~3900 orphaned
# `.tmpXXXXXX` directories left by runs that were KILLED — `tempfile` cleans on
# Drop, never on SIGKILL, and an OOM or an interrupted gate is exactly a SIGKILL.
# A full RAM disk then fails UNRELATED things: nextest aborted mid-report with
# `error writing to output`, and tests failed for want of space in ways that read
# like code defects. Same shape as the target-dir poisoning above — a wrong answer
# that looks like a real one.
#
# So the gate owns its scratch too, and puts it under the build directory that is
# already gitignored and already disposable. Slower per mutant than tmpfs; a
# mutation run is hours regardless, and the alternative is taking the whole box
# down with it.
# NOT under $CARGO_TARGET_DIR, and that mistake cost a CI round on #376: cargo-mutants
# copies the WORKSPACE (`rust/`) into $TMPDIR, so a scratch dir inside `rust/` makes the
# copy contain its own destination — it recursed
# `target-mutants/scratch/cargo-mutants-*.tmp/target-mutants/scratch/…` until
# `File name too long (os error 36)`. It did not show locally because the teeth use a
# STUB cargo that copies nothing, and the last real run predated this export.
#
# So: outside the repo entirely, disk-backed, stable across runs.
export TMPDIR="${XDG_CACHE_HOME:-$HOME/.cache}/prro-mutants-scratch"
mkdir -p "$TMPDIR"

# ── SHARD SPEC (bd PRRO_GATE-a0d) — validate BEFORE doing anything ───────────
#
# A malformed spec must be a usage error. The alternatives are both wrong: run the
# whole diff in every leg (correct, and it defeats the budget), or run nothing and
# report OK (the fail-open shape this script has already been bitten by three times).
# And never on `full`: that would write a PARTIAL committed baseline.
SHARD="${MUTATION_SHARD:-}"
if [ -n "$SHARD" ]; then
  if [ "$MODE" != diff ]; then
    echo "usage: MUTATION_SHARD applies to mode 'diff' only (got mode '$MODE')" >&2
    exit 2
  fi
  if ! [[ "$SHARD" =~ ^([0-9]+)/([1-9][0-9]*)$ ]] || [ "${BASH_REMATCH[1]}" -ge "${BASH_REMATCH[2]}" ]; then
    echo "usage: MUTATION_SHARD must be k/n with 0 <= k < n (got '$SHARD')" >&2
    exit 2
  fi
fi

MUT_ARGS=(-j "$JOBS")

# What the diff gate mutates: prro/src, and prro-release-trust/src — the self-update's trust
# check and download, MOVED out of prro/src/update (slice K1). Most of the tests that pin that
# code are prro's: they reach it through prro's re-exports and wrappers. cargo-mutants tests a
# mutant with its own package's tests only, so a mutant of the shared crate is tested with
# prro's tests too (TRUST_TEST_PKGS) — the gate it was under before the move. A run with no
# such mutant is invoked exactly as before.
DIFF_SRC=(prro/src prro-release-trust/src prro-updater/src)
TRUST_TEST_PKGS=(--test-package=prro --test-package=prro-release-trust)
# prro-updater/src — the update service (slice K2) — is mutated too, and its mutants are tested
# with ITS OWN tests: it never depends on prro and no prro test reaches it. Named explicitly
# (like the shared crate's packages above); once any --test-package is named it is the whole
# list for every mutant of that run, so prro's own mutants beside an updater mutant get prro's
# tests named as well (TRUST_TEST_PKGS already holds them).
UPDATER_TEST_PKGS=(--test-package=prro-updater)

case "$MODE" in
  full) ;;
  diff|plan)
    git fetch origin main -q 2>/dev/null || true
    # The base must RESOLVE. `git diff <missing ref>` fails, the `|| true` below swallows
    # it into an EMPTY diff, and an empty diff reads "nothing to mutate" -> exit 0: a gate
    # that passes because it could not see what to test. A shallow clone or a mistyped
    # MUTATION_BASE is all it takes.
    BASE_REF="${MUTATION_BASE:-origin/main}"
    if ! git rev-parse --verify --quiet "${BASE_REF}^{commit}" >/dev/null; then
      echo "FATAL: base ref '$BASE_REF' does not resolve to a commit — cannot build the" >&2
      echo "       diff, so there is nothing this gate could honestly report." >&2
      exit 2
    fi
    # `--relative` is LOAD-BEARING, and its absence made this gate VACUOUS.
    #
    # cargo-mutants runs from the cargo workspace (`rust/`) and matches `--in-diff`
    # paths against ITS view of the tree — `prro/src/...`. But `git diff` emits
    # REPO-relative paths regardless of cwd, i.e. `a/rust/prro/src/...`. Nothing
    # matched, so cargo-mutants logged "Diff changes no Rust source files", tested
    # ZERO mutants, and the gate below happily reported OK — for every PR since this
    # script was written. The comment that used to sit here asserted the paths were
    # already workspace-relative; it was simply wrong, and it read as authoritative.
    #
    # Caught 2026-08-01 while checking why the gate reported "caught this run: 0" on
    # two consecutive PRs. Verification if you ever doubt it: `cargo mutants --list
    # --in-diff <file>` on a diff you KNOW touches mutable code must print mutants,
    # not "no Rust source files". A silent zero is the failure signature.
    git diff --relative "$BASE_REF" -- "${DIFF_SRC[@]}" > /tmp/mutation.diff || true
    if [ ! -s /tmp/mutation.diff ]; then
      [ "$MODE" = plan ] && echo "mutants=0"
      echo "no prro/src diff vs $BASE_REF — nothing to mutate."
      exit 0
    fi
    # The unselected run below gets the shared crate's test packages when the diff holds its
    # source (the selected runs decide it per group, in run_named).
    if grep -q '^+++ b/prro-release-trust/' /tmp/mutation.diff; then
      MUT_ARGS+=("${TRUST_TEST_PKGS[@]}")
    fi
    if grep -q '^+++ b/prro-updater/' /tmp/mutation.diff; then
      if grep -q '^+++ b/prro/' /tmp/mutation.diff && ! grep -q '^+++ b/prro-release-trust/' /tmp/mutation.diff; then
        MUT_ARGS+=(--test-package=prro)
      fi
      MUT_ARGS+=("${UPDATER_TEST_PKGS[@]}")
    fi
    # Self-check for the failure above: every `+++ b/` path must be WORKSPACE-relative
    # (`prro/src/...`). If `--relative` is ever dropped again they become `rust/prro/...`,
    # cargo-mutants silently matches nothing, and the gate goes green without testing a
    # single mutant. Fail loudly instead — a gate that cannot bite must not report OK.
    if grep -q '^+++ b/rust/' /tmp/mutation.diff; then
      echo "FATAL: diff paths are REPO-relative (rust/prro/...); cargo-mutants --in-diff" >&2
      echo "       expects workspace-relative (prro/...) and would match NOTHING." >&2
      echo "       The 'git diff' above lost its --relative flag." >&2
      exit 2
    fi
    MUT_ARGS+=(--in-diff /tmp/mutation.diff)

    # `plan`: how many mutants does this diff hold? CI sizes its shard matrix from the
    # answer. NOT safety-critical, and deliberately so: an under-count only means fewer,
    # larger legs — every leg still partitions whatever it enumerates itself by k/n, so no
    # mutant can fall between legs because this number was wrong.
    if [ "$MODE" = plan ]; then
      PLAN_LIST="$(mktemp)"
      PLAN_LISTED=1
      cargo mutants --list --in-diff /tmp/mutation.diff > "$PLAN_LIST" 2>/dev/null || PLAN_LISTED=0
      PLAN_N="$(grep -c . "$PLAN_LIST" || true)"
      echo "mutants=${PLAN_N:-0}"
      # What a round's KEY is made of (scripts/mutation/carry_over.py: may a repeat round carry
      # over the legs that passed?): the diff, the mutants in order, the tool's version. A list
      # the tool FAILED to give is not left behind, nor half of the three — no key then, so a
      # full round, and never a failed plan.
      if [ -n "${MUTATION_PLAN_DIR:-}" ] && [ "$PLAN_LISTED" = 1 ]; then
        { mkdir -p "$MUTATION_PLAN_DIR" \
            && cp /tmp/mutation.diff "$MUTATION_PLAN_DIR/diff" \
            && cp "$PLAN_LIST" "$MUTATION_PLAN_DIR/mutants" \
            && cargo mutants --version > "$MUTATION_PLAN_DIR/version" 2>/dev/null; } \
          || rm -rf "$MUTATION_PLAN_DIR/diff" "$MUTATION_PLAN_DIR/mutants" "$MUTATION_PLAN_DIR/version"
      fi
      rm -f "$PLAN_LIST"
      exit 0
    fi

    if [ -n "$SHARD" ]; then
      # How many of the diff's mutants are THIS leg's? Asked of the tool itself, with the
      # exact flags the real run gets. Its exit status is checked on purpose: an error
      # here must NOT read as "my shard is empty" — that would be the three-week vacuity
      # (bd PRRO_GATE-1rw) relocated into the new code path.
      ALL_N="$(cargo mutants --list --in-diff /tmp/mutation.diff 2>/dev/null | grep -c . || true)"
      if ! MINE_LIST="$(cargo mutants --list --in-diff /tmp/mutation.diff --shard "$SHARD" 2>/dev/null)"; then
        echo "FATAL: 'cargo mutants --list --shard $SHARD' failed — this leg cannot tell which" >&2
        echo "       mutants are its own. Refusing to report OK." >&2
        exit 5
      fi
      MINE_N="$(printf '%s' "$MINE_LIST" | grep -c . || true)"
      echo "shard $SHARD: ${MINE_N:-0} of ${ALL_N:-0} mutant(s) in this diff"
      if [ "${ALL_N:-0}" -gt 0 ] && [ "${MINE_N:-0}" -eq 0 ]; then
        echo "shard $SHARD is EMPTY: the diff has $ALL_N mutant(s), all assigned to other shards. OK."
        exit 0
      fi
      MUT_ARGS+=(--shard "$SHARD")
    fi
    ;;
  file:*)
    MUT_ARGS+=(--file "prro/src/${MODE#file:}")
    ;;
  *)
    echo "usage: run.sh [full|diff|plan|file:<path>] [JOBS]" >&2
    exit 2
    ;;
esac

# ── PER-MUTANT TEST SELECTION (bd PRRO_GATE-a0d), mode `diff` only ───────────────
#
# MUTATION_SELECT=1 (default): each mutant runs only the test targets that can execute its
# code (scripts/mutation/select_tests.py — the rule and why it is a superset are in its
# header), then EVERY mutant those targets did not kill — missed or timed out — is run again
# on the FULL suite, and that verdict is the one that counts. A selection that is too small
# therefore costs time and shows up as a `selection gap`; it cannot create or hide a survivor.
# MUTATION_SELECT=0: the whole suite for every mutant, exactly as before.
# MUTATION_IN_PLACE=1 (CI): mutate the checkout itself instead of a copy per cargo-mutants
# run — the selected path makes several runs, and a copy per run would rebuild the workspace
# crates each time. Never on a working tree you care about: a killed run can leave a mutant.
SELECT="${MUTATION_SELECT:-1}"
case "$SELECT" in 0|1) ;; *) echo "usage: MUTATION_SELECT must be 0 or 1 (got '$SELECT')" >&2; exit 2 ;; esac

# One cargo-mutants run over exactly the mutants named in $1 (a file of names), into $2.
# Remaining args are extra cargo-mutants args (the selected targets). Refuses (exit 4) when
# the tool died before writing outcomes.json — the same refusal as the unselected path.
#
# The mutants are pinned twice, because neither pin alone holds: `--re ^<name>$` per mutant,
# AND an `--in-diff` synthesised from exactly their lines (the liveness probe's construction
# below). cargo-mutants 27.1.0 does NOT apply --re / exclude_re to struct-field-deletion
# mutants (`delete field x from struct S expression` — visit_expr_struct skips
# allows_mutant), so --re alone would drag in every such mutant of the whole diff; the
# synthetic diff confines those strays to the pinned lines, and the verdict check below
# ignores them (their own leg and group test them under their own selection).
run_named() {
  local names="$1" outdir="$2"; shift 2
  local re=() rc=0
  while IFS= read -r line; do
    [ -n "$line" ] && re+=(--re "$line")
  done < <(python3 - "$names" "$outdir.diff" <<'PY'
import re, sys
from collections import defaultdict
names, diff_out = sys.argv[1], sys.argv[2]
lines = defaultdict(set)
for l in open(names):
    l = l.rstrip("\n")
    if not l:
        continue
    print("^" + re.sub(r"([\\.+*?()|\[\]{}^$])", r"\\\1", l) + "$")
    path, line = l.split(":")[:2]
    lines[path].add(int(line))
with open(diff_out, "w") as d:
    for path in sorted(lines):
        src = open(path, encoding="utf-8", errors="replace").read().split("\n")
        d.write(f"--- a/{path}\n+++ b/{path}\n")
        for n in sorted(lines[path]):
            text = src[n - 1] if 0 < n <= len(src) else ""
            d.write(f"@@ -{n},1 +{n},1 @@\n-{text}\n+{text}\n")
PY
)
  # `--in-place` runs one mutant at a time and cargo-mutants refuses `--jobs` with it
  # ("the argument '--jobs <JOBS>' cannot be used with '--in-place'"), so the worker count
  # is passed only for the copying mode.
  local inplace=() jobs=(-j "$JOBS") pkgs=()
  [ "${MUTATION_IN_PLACE:-0}" = 1 ] && { inplace=(--in-place); jobs=(); }
  if [ "${MUTATION_IN_PLACE:-0}" = 1 ] && ! git diff --quiet -- "${DIFF_SRC[@]}"; then
    echo "FATAL: --in-place needs an unmodified prro/src, and it is modified (a mutant left" >&2
    echo "       behind by an interrupted run?). Refusing to test on top of it." >&2
    exit 4
  fi
  # A group holding a mutant of the shared release-trust crate runs prro's tests too (see
  # DIFF_SRC above); every other group is invoked exactly as before.
  if grep -q '^prro-release-trust/' "$names"; then
    pkgs=("${TRUST_TEST_PKGS[@]}")
  fi
  # A group holding an updater mutant names the updater's tests (and prro's, for prro mutants
  # in the same group — the shared crate's list already has them).
  if grep -q '^prro-updater/' "$names"; then
    if grep -q '^prro/' "$names" && ! grep -q '^prro-release-trust/' "$names"; then
      pkgs+=(--test-package=prro)
    fi
    pkgs+=("${UPDATER_TEST_PKGS[@]}")
  fi
  if [ "${#re[@]}" -eq 0 ] || [ ! -s "$outdir.diff" ]; then
    echo "FATAL: could not pin the mutants of $names (no names / no synthetic diff)." >&2
    exit 6
  fi
  echo ">>> cargo mutants ${jobs[*]} --in-diff <their lines> ${inplace[*]} ${pkgs[*]} $* ($(grep -c . "$names") mutant(s)) -o $outdir"
  cargo mutants "${jobs[@]}" --in-diff "$outdir.diff" "${inplace[@]}" "${pkgs[@]}" "${re[@]}" "$@" -o "$outdir" || rc=$?
  if [ "$rc" -ne 0 ] && [ ! -f "$outdir/mutants.out/outcomes.json" ]; then
    echo "FATAL: cargo-mutants exited $rc and wrote no outcomes.json — it did not run." >&2
    exit 4
  fi
}

MUT_RC=0
SELECTED=0
if [ "$MODE" = diff ] && [ "$SELECT" = 1 ]; then
  SEL="$(mktemp -d "$TMPDIR/select.XXXXXX")"
  if [ -n "$SHARD" ]; then
    printf '%s\n' "$MINE_LIST" | grep . > "$SEL/list.txt" || true
  elif ! cargo mutants --list --in-diff /tmp/mutation.diff > "$SEL/list.txt" 2>/dev/null; then
    echo "FATAL: 'cargo mutants --list' failed — cannot tell which mutants to select tests for." >&2
    exit 5
  fi
  if grep -q $'\x1b' "$SEL/list.txt"; then
    echo "FATAL: the mutant list carries terminal escape codes — names would not match" >&2
    echo "       any mutant. Refusing to pin runs by them." >&2
    exit 5
  fi
  if [ ! -s "$SEL/list.txt" ]; then
    echo "selection: the diff has no mutant — the unselected path proves that below."
  elif ! python3 "$ROOT/scripts/mutation/select_tests.py" groups --crate prro \
         --mutants "$SEL/list.txt" --out "$SEL" > "$SEL/select.log" 2>&1; then
    sed 's/^/    /' "$SEL/select.log" >&2
    echo "selection: the analysis FAILED — falling back to the full suite for every mutant." >&2
  else
    SELECTED=1
  fi
fi

if [ "$SELECTED" = 1 ]; then
  echo ">>> per-mutant test selection ($(grep -c . "$SEL/list.txt") mutant(s)); groups:"
  echo "    idx  kind    mutants  targets   files"
  sed 's/^/    /' "$SEL/groups.tsv"
  RECHECK="$SEL/recheck.names"
  : > "$RECHECK"
  while IFS=$'\t' read -r idx kind _ _ _; do
    cargs=()
    while IFS= read -r a; do [ -n "$a" ] && cargs+=("--cargo-arg=$a"); done < "$SEL/g$idx.args"
    run_named "$SEL/g$idx.names" "$SEL/g$idx" "${cargs[@]}"
  done < "$SEL/groups.tsv"
  # Phase 1 verdicts, checked group by group: every assigned mutant reached a verdict (a
  # regex that matched nothing must not read as "nothing survived"), and the SURVIVORS of the
  # SELECTED groups are collected for the full-suite re-run.
  #
  # A TIMEOUT is NOT re-run. The full suite contains the selected tests, so a mutant that hangs
  # them hangs the full suite too (or is killed there by another test): the re-run can only
  # answer "timeout" or "caught", never "missed" — and the gate's verdict is derived from
  # `missed` alone. The re-run therefore cannot change pass/fail; it only costs the full-suite
  # timeout (about an hour per hanging mutant), which twice pushed a leg of #510 past its
  # 150-minute limit and failed the gate as "cancelled" (2026-12-14, `i += 1` → `i *= 1` and
  # `from + pos + len` → `- len` in a parser loop: both loop forever, i.e. are detected).
  #
  # A survivor the baseline already ACCEPTS is NOT re-run either. The gate's verdict is "a NEW
  # survivor", and an accepted one is not new whatever the full suite says: the re-run can only
  # leave it "missed" (not new) or find it "caught" (not a survivor) — it cannot change
  # pass/fail. It costs a whole full-suite run per accepted mutant (1.5–2.5 hours in CI), which
  # cancelled three legs of #667 at their limit (2026-12-28: a leg with three accepted mutants
  # of one line can never end in time). A NEW survivor is still confirmed on the full suite.
  python3 - "$SEL" "$RECHECK" "$BASE/survivors.txt" <<'PY' || exit $?
import json, os, sys
sel, recheck, accepted_path = sys.argv[1], sys.argv[2], sys.argv[3]
accepted = set()
if os.path.exists(accepted_path):
    accepted = {l.rstrip("\n") for l in open(accepted_path) if l.strip()}
again = []
for line in open(os.path.join(sel, "groups.tsv")):
    idx, kind = line.split("\t")[:2]
    out = os.path.join(sel, f"g{idx}", "mutants.out")
    want = {l.rstrip("\n") for l in open(os.path.join(sel, f"g{idx}.names")) if l.strip()}
    d = json.load(open(os.path.join(out, "outcomes.json")))
    if any(o.get("summary") == "Failure" and o.get("scenario") == "Baseline" for o in d.get("outcomes", [])):
        sys.stderr.write(f"FATAL: group {idx}: the UNMUTATED baseline failed — zero mutants were tested.\n")
        sys.exit(3)
    if d.get("total_mutants", 0) > 0 and not sum(d.get(k, 0) for k in ("caught", "missed", "timeout", "unviable")):
        sys.stderr.write(f"FATAL: group {idx}: mutants were found but NONE were tested.\n")
        sys.exit(3)
    got = {}
    for v in ("caught", "missed", "timeout", "unviable"):
        p = os.path.join(out, v + ".txt")
        for l in (open(p) if os.path.exists(p) else []):
            if l.strip():
                got[l.rstrip("\n")] = v
    # Extras may only be the struct-field deletions --re cannot exclude (see run_named);
    # anything else, or an assigned mutant without a verdict, means the pinning failed.
    stray = {m for m in set(got) - want if ": delete field " not in m}
    if want - set(got) or stray:
        sys.stderr.write(f"FATAL: group {idx}: cargo-mutants gave verdicts for a different set of mutants "
                         f"than assigned (missing {sorted(want - set(got))[:3]}, extra {sorted(stray)[:3]}).\n")
        sys.exit(6)
    got = {m: v for m, v in got.items() if m in want}
    if kind == "select":
        for m in sorted(m for m, v in got.items() if v == "missed"):
            if m in accepted:
                print(f"accepted survivor (not re-run, see above): {m}")
            else:
                again.append(m)
        for m in sorted(m for m, v in got.items() if v == "timeout"):
            print(f"timeout (not re-run, see above): {m}")
open(recheck, "w").write("".join(m + "\n" for m in again))
PY
  if [ -s "$RECHECK" ]; then
    echo ">>> $(grep -c . "$RECHECK") mutant(s) survived their selected tests — re-running them on the FULL suite"
    run_named "$RECHECK" "$SEL/full"
  fi
  # The verdict: a re-run mutant gets its FULL-suite verdict, everything else its selected
  # one (a kill by a subset of the suite is a kill by the suite). Written where the
  # unselected path leaves it, so the guards and the baseline diff below are unchanged.
  rm -rf "$OUT"
  mkdir -p "$OUT"
  python3 - "$SEL" "$RECHECK" "$OUT" <<'PY' || exit $?
import json, os, sys
sel, recheck, out = sys.argv[1:4]
verdict, baselines, total = {}, [], 0
def load(d):
    res = {}
    for v in ("caught", "missed", "timeout", "unviable"):
        p = os.path.join(d, v + ".txt")
        for l in (open(p) if os.path.exists(p) else []):
            if l.strip():
                res[l.rstrip("\n")] = v
    o = json.load(open(os.path.join(d, "outcomes.json")))
    baselines.extend(x for x in o.get("outcomes", []) if x.get("scenario") == "Baseline")
    return res, o.get("total_mutants", 0)
for line in open(os.path.join(sel, "groups.tsv")):
    idx = line.split(chr(9))[0]
    want = {l.rstrip("\n") for l in open(os.path.join(sel, f"g{idx}.names")) if l.strip()}
    res, _ = load(os.path.join(sel, f"g{idx}", "mutants.out"))
    verdict.update({m: v for m, v in res.items() if m in want})  # strays: see run_named
    total += len(want)
again = [l.rstrip("\n") for l in open(recheck) if l.strip()]
if again:
    res, _ = load(os.path.join(sel, "full", "mutants.out"))
    res = {m: v for m, v in res.items() if m in set(again)}
    if set(res) != set(again):
        sys.stderr.write("FATAL: the full-suite re-run gave verdicts for a different set of mutants "
                         f"than asked (missing {sorted(set(again) - set(res))[:3]}).\n")
        sys.exit(6)
    gh = os.environ.get("GITHUB_ACTIONS") == "true"
    for m in again:
        if res[m] != verdict[m]:
            print(f"selection gap: {m} — {verdict[m]} on its selected tests, {res[m]} on the full suite")
            if gh:
                print(f"::warning::mutation test selection gap: {m} ({verdict[m]} -> {res[m]})")
        verdict[m] = res[m]
counts = {v: 0 for v in ("caught", "missed", "timeout", "unviable")}
for v in ("caught", "missed", "timeout", "unviable"):
    names = sorted(m for m, x in verdict.items() if x == v)
    counts[v] = len(names)
    open(os.path.join(out, v + ".txt"), "w").write("".join(m + "\n" for m in names))
json.dump(dict(total_mutants=total, outcomes=baselines, **counts), open(os.path.join(out, "outcomes.json"), "w"))
print(f"selection: {total} mutant(s): {counts['caught']} caught, {counts['missed']} missed, "
      f"{counts['timeout']} timeout, {counts['unviable']} unviable ({len(again)} re-run on the full suite)")
PY
else
  echo ">>> cargo mutants ${MUT_ARGS[*]}  (mode=$MODE, jobs=$JOBS)"
  # cargo-mutants exits non-zero when mutants survive; we do our own gating below.
  cargo mutants "${MUT_ARGS[@]}" || MUT_RC=$?
fi

# ── VACUITY GUARD: this gate used to be fail-OPEN ────────────────────────────
#
# The verdict below is derived purely from `missed.txt` vs the committed
# baseline. An EMPTY `missed.txt` therefore reported OK — no matter WHY it was
# empty. Three distinct failures all produced a confident green:
#   1. `--in-diff` matched nothing (the missing `--relative`, guarded above);
#   2. the UNMUTATED BASELINE failed, so cargo-mutants tested zero mutants and
#      bailed — observed 2026-08-01, `cs1_test_provenance` cannot run inside
#      cargo-mutants' copied tree because the copy carries no `.git`;
#   3. the build broke outright.
# For a project whose posture is fail-closed everywhere else, a gate that
# reports success when it could not run is the wrong default. So: if mutants
# were FOUND but none reached a verdict, refuse to pass.
# cargo-mutants can die BEFORE writing outcomes.json (a copy failure, a broken build).
# The guard below reads that file, so without this arm the whole vacuity check is skipped
# and the verdict falls through to an empty missed.txt — i.e. fail-OPEN again, which is
# exactly how #376 got a green 24-second "OK" out of a run that tested nothing.
# cargo-mutants exits non-zero when mutants SURVIVE too, so a non-zero code alone is not
# an error; the fatal combination is non-zero AND no outcomes to reason about.
if [ "$MUT_RC" -ne 0 ] && [ ! -f "$OUT/outcomes.json" ]; then
  echo "FATAL: cargo-mutants exited $MUT_RC and wrote no outcomes.json — it did not run." >&2
  exit 4
fi
TOTAL_MUTANTS=0
if [ -f "$OUT/outcomes.json" ]; then
  TOTAL_MUTANTS="$(python3 -c 'import json,sys; print(json.load(open(sys.argv[1])).get("total_mutants",0))' \
    "$OUT/outcomes.json" 2>/dev/null || echo 0)"
  python3 - "$OUT/outcomes.json" <<'PY' || exit 3
import json, sys
d = json.load(open(sys.argv[1]))
total = d.get("total_mutants", 0)
tested = sum(d.get(k, 0) for k in ("caught", "missed", "timeout", "unviable"))
baseline_failed = any(
    o.get("summary") == "Failure" and o.get("scenario") == "Baseline"
    for o in d.get("outcomes", [])
)
if baseline_failed:
    sys.exit("FATAL: the UNMUTATED baseline failed — zero mutants were tested. "
             "The gate cannot bite; fix the baseline before trusting it.")
if total > 0 and tested == 0:
    sys.exit(f"FATAL: {total} mutants were found but NONE were tested. "
             "The gate cannot bite.")
PY
fi

# ── LIVENESS PROBE: a ZERO-mutant diff run must PROVE it (bd PRRO_GATE-1rw, item 2) ──
#
# The guards above cover every way the gate can report OK on a run that tested nothing —
# EXCEPT the original one. `total == 0` still falls straight through, and "zero mutants"
# is exactly the signature the vacuous gate produced for three weeks: cargo-mutants
# printed `Diff changes no Rust source files`, tested nothing, and the gate said OK.
#
# A zero CAN be legitimate: a diff of comments, imports or `mod` lines mutates nothing.
# So the assertion is NOT "the diff must produce mutants" — that would RED honest
# comment-only PRs and be tuned away within a month. It is the weaker, exactly-true one:
# whatever this diff contains, the `--in-diff` MECHANISM must still be able to match.
#
# Proven by construction: take a mutant cargo-mutants can enumerate in `prro/src` right
# now, synthesise a one-line diff at its own line, and feed it back through the SAME
# `--in-diff` path. That diff is known-good by definition, so a zero there is never
# about the change under test — it is the mechanism, and the gate refuses.
#
# Chosen over the tempting alternative ("the touched FILES have mutants, so the diff
# should too"): a mutant's line is its function signature, and an edit deep inside a body
# legitimately matches nothing. That check would fire on honest PRs; this one cannot.
# Costs ~1.3s, and only on the zero path.
if [ "$MODE" = "diff" ] && [ "$TOTAL_MUTANTS" -eq 0 ]; then
  PROBE_LIST="$(mktemp)"; PROBE_DIFF="$(mktemp)"
  trap 'rm -f "$PROBE_LIST" "$PROBE_DIFF"' EXIT
  cargo mutants --list 2>/dev/null | grep '^prro/src/' > "$PROBE_LIST" || true
  if [ ! -s "$PROBE_LIST" ]; then
    echo "FATAL: cargo-mutants enumerates NO mutant in prro/src at all." >&2
    echo "       The zero above says nothing about this diff — the tool cannot see the" >&2
    echo "       crate (features? manifest? workspace layout?). Refusing to report OK." >&2
    exit 5
  fi
  PROBE_ENTRY="$(head -1 "$PROBE_LIST")"
  PROBE_FILE="${PROBE_ENTRY%%:*}"
  PROBE_REST="${PROBE_ENTRY#*:}"
  PROBE_LINE="${PROBE_REST%%:*}"
  # Read defensively. Without this the canary run showed `sed: can't read …` and the
  # gate died at exit 2 under `set -e` — the SAME code as the repo-relative refusal,
  # from a completely different cause. A guard that reports the wrong reason is how the
  # three-week defect stayed invisible; this one names itself.
  PROBE_TEXT=""
  [ -f "$PROBE_FILE" ] && PROBE_TEXT="$(sed -n "${PROBE_LINE}p" "$PROBE_FILE" 2>/dev/null || true)"
  if [ -z "$PROBE_TEXT" ]; then
    echo "FATAL: cargo-mutants listed a mutant at $PROBE_ENTRY, but that file/line could" >&2
    echo "       not be read back — the probe cannot be built, so the zero above is" >&2
    echo "       unverifiable. Refusing to report OK." >&2
    exit 5
  fi
  {
    printf -- '--- a/%s\n+++ b/%s\n' "$PROBE_FILE" "$PROBE_FILE"
    printf -- '@@ -%d,1 +%d,1 @@\n' "$PROBE_LINE" "$PROBE_LINE"
    printf -- '-%s\n' "$PROBE_TEXT"
    printf -- '+%s\n' "$PROBE_TEXT"
  } > "$PROBE_DIFF"
  PROBE_HITS="$(cargo mutants --list --in-diff "$PROBE_DIFF" 2>/dev/null | grep -c . || true)"
  if [ "${PROBE_HITS:-0}" -eq 0 ]; then
    echo "FATAL: --in-diff matched NOTHING for a diff synthesised from a KNOWN mutant" >&2
    echo "       ($PROBE_ENTRY)." >&2
    echo "       So the zero mutants above are the MECHANISM, not the change under test —" >&2
    echo "       the same failure that made this gate vacuous for three weeks." >&2
    exit 5
  fi
  echo "zero mutants in this diff — and the --in-diff mechanism is PROVEN live" \
       "(probe matched $PROBE_HITS on $PROBE_FILE:$PROBE_LINE)."
fi

# ── analysis vs the committed baseline ──────────────────────────────────────
CUR_SURV="$OUT/missed.txt"
CUR_CAUGHT="$OUT/caught.txt"
BASE_SURV="$BASE/survivors.txt"
# cargo-mutants writes NO `mutants.out/` directory when a run tests zero mutants
# (e.g. an `--in-diff` diff of pure plumbing / macro-generated code). Without
# the dir, the empty-file guards below fail `No such file or directory` (exit 1)
# and the gate reports a spurious failure. Zero mutants ⇒ zero NEW survivors ⇒
# the gate must PASS, so ensure the dir exists first.
mkdir -p "$OUT"
[ -f "$CUR_SURV" ]  || : > "$CUR_SURV"
[ -f "$CUR_CAUGHT" ] || : > "$CUR_CAUGHT"
[ -f "$BASE_SURV" ] || : > "$BASE_SURV"

NEW="$(comm -23 <(sort -u "$CUR_SURV") <(sort -u "$BASE_SURV") || true)"
CLOSED="$(comm -13 <(sort -u "$CUR_SURV") <(sort -u "$BASE_SURV") || true)"
# Regression: a mutant that the baseline recorded as SURVIVING is now CAUGHT →
# good (CLOSED, above). The dangerous regression — a baseline-caught mutant now
# surviving — is exactly a NEW survivor that also appears in the baseline record,
# which `NEW` already surfaces (it was not in survivors before, now it is).

echo ""
echo "═══════════════════ MUTATION SUMMARY (mode=$MODE) ═══════════════════"
printf "  caught this run   : %s\n" "$(wc -l < "$CUR_CAUGHT" | tr -d ' ')"
printf "  survivors this run: %s\n" "$(wc -l < "$CUR_SURV" | tr -d ' ')"
if [ -n "$NEW" ]; then
  echo "  🔴 NEW survivors (no test kills these — add teeth):"
  echo "$NEW" | sed 's/^/       /'
fi
if [ -n "$CLOSED" ]; then
  echo "  🟢 CLOSED since baseline (teeth added / code changed):"
  echo "$CLOSED" | sed 's/^/       /'
fi
[ -z "$NEW$CLOSED" ] && echo "  no change vs baseline."
echo "═════════════════════════════════════════════════════════════════════"

if [ "$MODE" = full ]; then
  echo ">>> refreshing the committed baseline at docs/mutation/baseline/"
  mkdir -p "$BASE"
  cp "$OUT/missed.txt"   "$BASE/survivors.txt"
  cp "$OUT/outcomes.json" "$BASE/outcomes.json" 2>/dev/null || true
  cp "$OUT/mutants.json"  "$BASE/mutants.json"  2>/dev/null || true
  echo "    baseline refreshed — review + commit docs/mutation/baseline/"
fi

# Gate: a fresh survivor is a real teeth-gap in changed/new code.
if [ -n "$NEW" ]; then
  echo "FAIL: $(echo "$NEW" | grep -c .) new survivor(s)." >&2
  exit 1
fi
echo "OK."
