#!/usr/bin/env bash
# FW-1 — TEETH for the mutation diff-gate (scripts/mutation/run.sh).
#
# WHY THIS EXISTS. The inventory gate has had `inventory_gate_teeth.sh` since
# 2026-07-24; the mutation gate had nothing, and it rotted silently. On
# 2026-08-01 it turned out to be VACUOUS and FAIL-OPEN — three independent
# defects, each of which made it report a confident `OK` while testing zero
# mutants (bd PRRO_GATE-1rw):
#
#   1. `--in-diff` matched NOTHING. cargo-mutants runs from the cargo workspace
#      (`rust/`) and matches diff paths against `prro/src/...`, but `git diff`
#      emits REPO-relative paths, so the script produced `a/rust/prro/src/...`.
#   2. The UNMUTATED BASELINE failed, so cargo-mutants bailed before testing any
#      mutant.
#   3. The verdict came from `missed.txt` with `cargo mutants` under `|| true`,
#      so an EMPTY `missed.txt` read as success no matter WHY it was empty.
#
# A gate nobody proves can fail is a gate that eventually cannot. So each case
# below drives the REAL `run.sh` verbatim and asserts its EXIT CODE. Only the
# INPUTS are synthetic: a throwaway git fixture plus a STUB `cargo mutants` that
# writes controlled `mutants.out/` artifacts. That keeps a case at well under a
# second — the real gate needs ~20 minutes, which is precisely why it was never
# re-verified by hand.
#
# Cases (the script PASSES iff every case matches its expected exit code):
#   T1 clean run, no new survivor                  -> 0  (gate passes)
#   T2 a NEW survivor vs the baseline              -> 1  (the FW-1 ratchet)
#   T3 `--relative` dropped from the git diff      -> 2  (defect 1 above)
#   T4 the unmutated baseline failed               -> 3  (defect 2 above)
#   T5 mutants found but NONE tested               -> 3  (defect 3 above)
#   T6 zero mutants legitimately (plumbing diff)   -> 0  (the guard must NOT over-fire)
#   T7 a baseline-known survivor, still surviving  -> 0  (ratchet ≠ absolute bar)
#   T13-T19 SHARDING (bd PRRO_GATE-a0d): the diff is split over parallel CI legs so the
#        gate fits its time budget. Every way a shard could silently test NOTHING —
#        a malformed spec, a base ref that does not resolve, a `--list --shard` that
#        errors — must refuse, and a genuinely empty shard must say so and pass.
#   carry_over_teeth.py  A REPEAT ROUND: a leg carried over from the previous round does not
#        run, so every way to carry one over wrongly must end in a full round.
#
# T6 and T7 are the negative teeth and they matter as much as the rest: a guard
# that fails closed on everything would pass T3-T5 while making the gate useless.
#
# Run: scripts/mutation/run_teeth.sh   (from anywhere in the repo)
set -euo pipefail

REAL_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
GATE_SRC="$REAL_DIR/run.sh"
PASS=0
FAILED=0

# ── the STUB `cargo mutants` ────────────────────────────────────────────────
# Emulates the artifacts cargo-mutants leaves in `mutants.out/`, driven by
# $TEETH_SCENARIO. Deliberately NOT a mock of cargo-mutants' behaviour — only of
# its OUTPUT, which is the sole thing run.sh reads.
write_stub_cargo() {
  local bin="$1"
  mkdir -p "$bin"
  cat > "$bin/cargo" <<'STUB'
#!/usr/bin/env bash
# Only `cargo mutants ...` is emulated; anything else is a no-op success.
[ "${1:-}" = "mutants" ] || exit 0
[ "${2:-}" = "--version" ] && { echo "cargo-mutants 27.1.0"; exit 0; }
# `--list` is the LIVENESS PROBE's channel (bd PRRO_GATE-1rw): it enumerates without
# testing, so it writes no mutants.out and just prints. Two knobs, because the probe
# asks two different questions and they fail independently: can the tool enumerate
# prro/src at all, and does `--in-diff` still MATCH a diff synthesised from what it
# enumerated.
for a in "$@"; do [ "$a" = "--list" ] && LISTING=1; done
for a in "$@"; do [ "$a" = "--in-diff" ] && IN_DIFF=1; done
for a in "$@"; do [ "$a" = "--shard" ] && SHARDED=1; done
# Like cargo-mutants 27.1.0 (checked with `cargo mutants --list --in-place -j 1`): the worker
# count cannot be combined with --in-place — an argument error, before anything runs.
for a in "$@"; do case "$a" in --in-place) IN_PLACE=1 ;; -j|--jobs|--jobs=*) JOBS_ARG=1 ;; esac; done
if [ "${IN_PLACE:-0}" = 1 ] && [ "${JOBS_ARG:-0}" = 1 ]; then
  echo "error: the argument '--in-place' cannot be used with '--jobs <JOBS>'" >&2
  exit 2
fi
# The run's ONE mutant, per scenario — `--list` must name the same mutant the run reports,
# or the selected path rightly refuses (exit 6: verdicts for a different set of mutants).
case "${TEETH_SCENARIO:-clean}" in
  new_survivor)   NAME='prro/src/a.rs:9:9: replace brand_new with 0' ;;
  known_survivor) NAME='prro/src/a.rs:5:5: replace known_gap with 0' ;;
  # A mutant of the shared release-trust crate (K1), caught.
  trust)          NAME='prro-release-trust/src/b.rs:1:1: replace x with y' ;;
  # A mutant of the update service (K2), caught; with a prro mutant on a line no item holds
  # (so the selection puts both in the FULL group); and with a shared-crate mutant too.
  updater)        NAME='prro-updater/src/c.rs:1:1: replace x with y' ;;
  updater_mix)    NAME='prro/src/a.rs:9:9: replace z with 0'
                  NAME2='prro-updater/src/c.rs:1:1: replace x with y' ;;
  updater_mix3)   NAME='prro/src/a.rs:9:9: replace z with 0'
                  NAME2='prro-updater/src/c.rs:1:1: replace x with y'
                  NAME3='prro-release-trust/src/b.rs:1:1: replace x with y' ;;
  *)              NAME='prro/src/a.rs:1:1: replace x with y' ;;
esac
# Every mutant of the run, one per line (one, except in the K2 mix scenarios).
names() {
  printf '%s\n' "$NAME"
  if [ -n "${NAME2:-}" ]; then printf '%s\n' "$NAME2"; fi
  if [ -n "${NAME3:-}" ]; then printf '%s\n' "$NAME3"; fi
}
# A SELECTED run (per-mutant test selection) passes the chosen targets as --cargo-arg; the
# full-suite re-run of its survivors does not.
SELECTED_RUN=0
for a in "$@"; do case "$a" in --cargo-arg=*) SELECTED_RUN=1 ;; esac; done
prev=""; OUTDIR="."; DIFF=""
for a in "$@"; do
  [ "$prev" = "-o" ] && OUTDIR="$a"
  [ "$prev" = "--in-diff" ] && DIFF="$a"
  prev="$a"
done
if [ "${LISTING:-0}" = 1 ]; then
  printf '%s\n' "$*" >> "${TEETH_LIST_WITNESS:-/dev/null}"
  # The tool lists something and then fails.
  [ -n "${TEETH_LIST_FAILS:-}" ] && { names; exit 1; }
  # A zero-mutant diff lists nothing for the REAL diff; the liveness probe's synthesised diff
  # (a temp file) still matches in `live` mode.
  if [ "${TEETH_SCENARIO:-clean}" = zero_mutants ] && [ "$DIFF" = /tmp/mutation.diff ]; then
    exit 0
  fi
  # A SHARDED listing answers "how many of this diff's mutants are MINE". Two knobs:
  # the shard is genuinely empty, or the tool rejects the flag outright.
  if [ "${SHARDED:-0}" = 1 ]; then
    case "${TEETH_SHARD_LIST:-same}" in
      0)    exit 0 ;;
      fail) echo "error: unexpected argument '--shard' found" >&2; exit 2 ;;
    esac
  fi
  case "${TEETH_PROBE:-live}" in
    # Like cargo-mutants 27.1.0 (checked: `CARGO_TERM_COLOR=always cargo mutants --list`):
    # with colours forced, the listed names carry ESC sequences around the function name.
    live)        if [ "${CARGO_TERM_COLOR:-}" = always ]; then
                   names | sed 's/replace \([^ ]*\)/replace \x1b[38;5;13m\1\x1b[0m/'
                 else
                   names
                 fi ;;
    # The mechanism is dead: enumeration works, `--in-diff` matches nothing. This is the
    # exact shape of the three-week vacuity — and the shape `total == 0` used to hide.
    dead_indiff) [ "${IN_DIFF:-0}" = 1 ] || printf '%s\n' "$NAME" ;;
    # The tool cannot see the crate at all (features / manifest / layout broken).
    blind)       : ;;
  esac
  exit 0
fi
# T8 witness: record whether the gate isolated the build directory before
# invoking us (bd PRRO_GATE-9g5 — a shared target dir gets MUTATED artifacts).
printf '%s\n' "${CARGO_TARGET_DIR:-<unset>}" > "${TEETH_TARGET_WITNESS:-/dev/null}"
printf '%s\n' "${TMPDIR:-<unset>}" > "${TEETH_TMPDIR_WITNESS:-/dev/null}"
# Sharding witness: the exact arguments the gate handed to the real run.
printf '%s\n' "$*" >> "${TEETH_ARGV_WITNESS:-/dev/null}"
out="$OUTDIR/mutants.out"
mkdir -p "$out"
: > "$out/caught.txt"
: > "$out/missed.txt"
: > "$out/unviable.txt"
: > "$out/timeout.txt"
case "${TEETH_SCENARIO:-clean}" in
  clean|trust)
    printf '%s\n' "$NAME" > "$out/caught.txt"
    cat > "$out/outcomes.json" <<'J'
{"total_mutants":1,"caught":1,"missed":0,"timeout":0,"unviable":0,
 "outcomes":[{"scenario":"Baseline","summary":"Success"}]}
J
    ;;
  updater|updater_mix|updater_mix3)
    names > "$out/caught.txt"
    n="$(grep -c . "$out/caught.txt")"
    printf '{"total_mutants":%s,"caught":%s,"missed":0,"timeout":0,"unviable":0,\n "outcomes":[{"scenario":"Baseline","summary":"Success"}]}\n' "$n" "$n" > "$out/outcomes.json"
    ;;
  new_survivor|survivor)
    # `survivor` is the same finding on line 1, where an item holds it — so the selected
    # path selects tests for it and must CONFIRM it on the full suite before going RED.
    printf '%s\n' "$NAME" > "$out/missed.txt"
    cat > "$out/outcomes.json" <<'J'
{"total_mutants":1,"caught":0,"missed":1,"timeout":0,"unviable":0,
 "outcomes":[{"scenario":"Baseline","summary":"Success"}]}
J
    ;;
  known_survivor)
    printf '%s\n' "$NAME" > "$out/missed.txt"
    cat > "$out/outcomes.json" <<'J'
{"total_mutants":1,"caught":0,"missed":1,"timeout":0,"unviable":0,
 "outcomes":[{"scenario":"Baseline","summary":"Success"}]}
J
    ;;
  gap)
    # The selection missed the killer: the selected tests let the mutant live, the full
    # suite kills it. The verdict must be the full suite's (caught), reported as a gap.
    if [ "$SELECTED_RUN" = 1 ]; then printf '%s\n' "$NAME" > "$out/missed.txt"
    else printf '%s\n' "$NAME" > "$out/caught.txt"; fi
    cat > "$out/outcomes.json" <<'J'
{"total_mutants":1,"caught":0,"missed":1,"timeout":0,"unviable":0,
 "outcomes":[{"scenario":"Baseline","summary":"Success"}]}
J
    ;;
  hang)
    # The mutant makes its tests loop forever (`i += 1` -> `i *= 1` in a parser loop):
    # cargo-mutants kills the run at its timeout and reports TIMEOUT, on any set of tests.
    printf '%s\n' "$NAME" > "$out/timeout.txt"
    cat > "$out/outcomes.json" <<'J'
{"total_mutants":1,"caught":0,"missed":0,"timeout":1,"unviable":0,
 "outcomes":[{"scenario":"Baseline","summary":"Success"}]}
J
    ;;
  stray_field)
    # cargo-mutants 27.1.0 ignores --re for struct-field deletions, so a pinned run can also
    # report one it was not asked for. Its verdict belongs to its own leg: ignored here.
    printf '%s\n' "$NAME" > "$out/caught.txt"
    printf '%s\n' 'prro/src/a.rs:1:1: delete field x from struct S expression in a' > "$out/missed.txt"
    cat > "$out/outcomes.json" <<'J'
{"total_mutants":2,"caught":1,"missed":1,"timeout":0,"unviable":0,
 "outcomes":[{"scenario":"Baseline","summary":"Success"}]}
J
    ;;
  dropped)
    # The run reports a verdict for a DIFFERENT mutant than it was asked to test (a --re
    # that matched the wrong thing): the assigned mutant was never tested.
    printf '%s\n' 'prro/src/a.rs:7:7: replace other with 1' > "$out/caught.txt"
    cat > "$out/outcomes.json" <<'J'
{"total_mutants":1,"caught":1,"missed":0,"timeout":0,"unviable":0,
 "outcomes":[{"scenario":"Baseline","summary":"Success"}]}
J
    ;;
  baseline_failed)
    # cargo-mutants bails: the unmutated tree does not pass its own tests.
    cat > "$out/outcomes.json" <<'J'
{"total_mutants":13,"caught":0,"missed":0,"timeout":0,"unviable":0,
 "outcomes":[{"scenario":"Baseline","summary":"Failure"}]}
J
    ;;
  found_none_tested)
    # Mutants enumerated, none reached a verdict (the --in-diff mismatch shape).
    cat > "$out/outcomes.json" <<'J'
{"total_mutants":13,"caught":0,"missed":0,"timeout":0,"unviable":0,
 "outcomes":[{"scenario":"Baseline","summary":"Success"}]}
J
    ;;
  died_no_outcomes)
    # cargo-mutants aborted before writing outcomes.json (a copy failure, a broken
    # build). Nothing to reason about — the gate must refuse, not fall through to an
    # empty missed.txt. This is the #376 shape.
    echo "Error: Failed to copy ... File name too long (os error 36)" >&2
    exit 1
    ;;
  zero_mutants)
    # A legitimate no-op: the diff touched nothing mutable.
    cat > "$out/outcomes.json" <<'J'
{"total_mutants":0,"caught":0,"missed":0,"timeout":0,"unviable":0,
 "outcomes":[{"scenario":"Baseline","summary":"Success"}]}
J
    ;;
esac
exit 0
STUB
  chmod +x "$bin/cargo"
  # run.sh refuses to start unless cargo-mutants looks installed.
  printf '#!/usr/bin/env bash\nexit 0\n' > "$bin/cargo-mutants"
  chmod +x "$bin/cargo-mutants"
}

# run_case NAME EXPECTED_EXIT SCENARIO [BASELINE_SURVIVORS] [MUTATE_GATE_SED] [PROBE] [EXTRA_ENV] [MODE]
#   EXTRA_ENV: space-separated NAME=value pairs exported into the gate (sharding cases).
#   MODE:      the gate's first argument (default `diff`).
run_case() {
  local name="$1" expect="$2" scenario="$3" baseline="${4:-}" mutate="${5:-}" probe="${6:-live}"
  local extra_env="${7:-}" mode="${8:-diff}"
  local R; R="$(mktemp -d)"
  mkdir -p "$R/rust/prro/src" "$R/docs/mutation/baseline" "$R/scripts/mutation" "$R/bin"
  cp "$GATE_SRC" "$R/scripts/mutation/run.sh"
  [ -n "${TEETH_NO_SELECTOR:-}" ] || cp "$REAL_DIR/select_tests.py" "$R/scripts/mutation/select_tests.py"
  mkdir -p "$R/rust/prro/tests"
  printf 'use prro::a;\n#[test]\nfn t() { a::a(); }\n' > "$R/rust/prro/tests/t_a.rs"
  printf '#[test]\nfn t() {}\n' > "$R/rust/prro/tests/t_other.rs"
  # T3 mutates the gate itself — the canary for the defect that started all this.
  [ -n "$mutate" ] && sed -i "$mutate" "$R/scripts/mutation/run.sh"
  printf '%s' "$baseline" > "$R/docs/mutation/baseline/survivors.txt"
  write_stub_cargo "$R/bin"

  (
    cd "$R"
    git init -q
    git config user.email t@t; git config user.name t
    printf 'fn a() {}\n' > rust/prro/src/a.rs
    # K1: the shared release-trust crate's source, changed below too when asked.
    if [ -n "${TEETH_TRUST_DIFF:-}" ]; then
      mkdir -p rust/prro-release-trust/src
      printf 'fn b() {}\n' > rust/prro-release-trust/src/b.rs
    fi
    # K2: the update service's source, changed below too when asked.
    if [ -n "${TEETH_UPDATER_DIFF:-}" ]; then
      mkdir -p rust/prro-updater/src
      printf 'fn c() {}\n' > rust/prro-updater/src/c.rs
    fi
    git add -A; git commit -qm base
    # No real remote: point `origin/main` at the base commit directly.
    git update-ref refs/remotes/origin/main HEAD
    # A real, non-empty prro/src diff so the gate reaches cargo-mutants (unless a K2 case asks
    # for a diff of the update service alone).
    if [ -z "${TEETH_NO_PRRO_CHANGE:-}" ]; then
      printf 'fn a() { let _ = 1 > 0; }\n' > rust/prro/src/a.rs
    fi
    if [ -n "${TEETH_TRUST_DIFF:-}" ]; then
      printf 'fn b() { let _ = 1 > 0; }\n' > rust/prro-release-trust/src/b.rs
    fi
    if [ -n "${TEETH_UPDATER_DIFF:-}" ]; then
      printf 'fn c() { let _ = 1 > 0; }\n' > rust/prro-updater/src/c.rs
    fi
    # CI tests a checkout of the PR: the change is COMMITTED (what --in-place requires).
    if [ -n "${TEETH_COMMIT_CHANGE:-}" ]; then git add -A; git commit -qm change; fi
  )

  local rc=0
  # Inherit a DELIBERATELY shared target dir, so T8 proves the gate overrides it
  # rather than merely happening to run in a clean environment.
  ( cd "$R" && PATH="$R/bin:$PATH" TEETH_SCENARIO="$scenario" TEETH_PROBE="$probe" \
      CARGO_TARGET_DIR="$R/shared-target" TEETH_TARGET_WITNESS="$R/target_witness" \
      TMPDIR="$R/ramdisk-pretend" TEETH_TMPDIR_WITNESS="$R/tmpdir_witness" \
      TEETH_ARGV_WITNESS="$R/argv_witness" TEETH_LIST_WITNESS="$R/list_witness" \
      env $extra_env bash scripts/mutation/run.sh "$mode" 1 ) > "$R/out.log" 2>&1 || rc=$?
  LAST_ARGV_WITNESS="$(cat "$R/argv_witness" 2>/dev/null || echo '<never-invoked>')"
  LAST_LIST_WITNESS="$(cat "$R/list_witness" 2>/dev/null || echo '<never-listed>')"
  LAST_OUT="$(cat "$R/out.log" 2>/dev/null || true)"
  LAST_TARGET_WITNESS="$(cat "$R/target_witness" 2>/dev/null || echo '<never-invoked>')"
  LAST_TMPDIR_WITNESS="$(cat "$R/tmpdir_witness" 2>/dev/null || echo '<never-invoked>')"
  LAST_FIXTURE_ROOT="$R"

  if [ "$rc" -eq "$expect" ]; then
    echo "✅ $name (exit $rc == expected $expect)"
    PASS=$((PASS + 1))
  else
    echo "❌ $name (exit $rc, expected $expect)"
    sed 's/^/    | /' "$R/out.log"
    FAILED=$((FAILED + 1))
  fi
  rm -rf "$R"
}

KNOWN='prro/src/a.rs:5:5: replace known_gap with 0'
# Every guard case runs twice: the unselected path (MUTATION_SELECT=0, as before) and the
# per-mutant selection path (bd PRRO_GATE-a0d) — which must refuse exactly the same way.
for SELMODE in 0 1; do
run_case "[select=$SELMODE] T1 clean run, no new survivor -> gate PASSES" 0 clean "" "" live "MUTATION_SELECT=$SELMODE"
run_case "[select=$SELMODE] T2 NEW survivor vs baseline -> RED" 1 new_survivor "" "" live "MUTATION_SELECT=$SELMODE"
# T3: strip `--relative`, exactly as the gate shipped for three weeks. The diff
# then carries repo-relative paths and the self-check must refuse to proceed —
# WITHOUT it this case exits 0, which is the bug in one line.
run_case "[select=$SELMODE] T3 --relative dropped -> refuses (repo-relative paths)" 2 clean "" \
  's/git diff --relative "\$BASE_REF"/git diff "$BASE_REF"/' live "MUTATION_SELECT=$SELMODE"
run_case "[select=$SELMODE] T4 unmutated baseline failed -> refuses (vacuity guard)" 3 baseline_failed "" "" live "MUTATION_SELECT=$SELMODE"
run_case "[select=$SELMODE] T5 mutants found but none tested -> refuses (vacuity guard)" 3 found_none_tested "" "" live "MUTATION_SELECT=$SELMODE"
run_case "[select=$SELMODE] T6 zero mutants legitimately -> gate PASSES (guard must not over-fire)" 0 zero_mutants "" "" live "MUTATION_SELECT=$SELMODE"
run_case "[select=$SELMODE] T7 baseline-KNOWN survivor still surviving -> gate PASSES (ratchet)" 0 known_survivor "$KNOWN
" "" live "MUTATION_SELECT=$SELMODE"
# T10 — cargo-mutants DIED before writing outcomes.json. The vacuity guard reads that
# file, so without an explicit arm the whole check is skipped and the verdict falls
# through to an empty missed.txt: fail-OPEN. That is exactly how #376 produced a green
# 24-second "OK" from a run that tested nothing (a recursive tree copy, my own bug).
run_case "[select=$SELMODE] T10 cargo-mutants died, no outcomes.json -> refuses" 4 died_no_outcomes "" "" live "MUTATION_SELECT=$SELMODE"
# T11/T12 — bd PRRO_GATE-1rw item 2: "zero mutants" must never again read as "pass".
#
# T6 above pins the legitimate zero (a comment-only diff mutates nothing) and must STAY
# green — which is precisely why the zero could not simply be made fatal. These two pin
# the OTHER zero: the one the mechanism produced. T11 is the three-week defect's own
# shape (enumeration fine, `--in-diff` matches nothing); T12 is the blunter case where
# the tool cannot see the crate at all. The pair is what makes T6 safe to keep.
run_case "[select=$SELMODE] T11 zero mutants because --in-diff matched nothing -> refuses" 5 zero_mutants "" "" dead_indiff "MUTATION_SELECT=$SELMODE"
run_case "[select=$SELMODE] T12 zero mutants and prro/src not enumerable at all -> refuses" 5 zero_mutants "" "" blind "MUTATION_SELECT=$SELMODE"
done

# T8 — the gate must ISOLATE its build directory (bd PRRO_GATE-9g5, P1).
#
# `run_case` deliberately exports a shared CARGO_TARGET_DIR into the gate. If the
# gate passes that through, cargo-mutants writes MUTATED production artifacts
# into it, and the next ordinary test run links against a mutant — observed on
# 2026-08-01 as a directed fuzzer tooth failing with a completely plausible
# message. The witness is recorded by the stub at the moment it is invoked, so
# this asserts what the gate ACTUALLY passed down, not what the script says.
if [ "$LAST_TARGET_WITNESS" = "<never-invoked>" ]; then
  echo "❌ T8 gate isolates CARGO_TARGET_DIR (cargo-mutants was never invoked)"
  FAILED=$((FAILED + 1))
elif [ "$LAST_TARGET_WITNESS" = "<unset>" ] || case "$LAST_TARGET_WITNESS" in *shared-target) true ;; *) false ;; esac; then
  echo "❌ T8 gate isolates CARGO_TARGET_DIR (leaked the caller's: $LAST_TARGET_WITNESS)"
  FAILED=$((FAILED + 1))
else
  echo "✅ T8 gate isolates CARGO_TARGET_DIR ($LAST_TARGET_WITNESS)"
  PASS=$((PASS + 1))
fi

# T9 — the gate must own its SCRATCH too (bd PRRO_GATE-9g5, second half).
#
# `run_case` hands the gate a TMPDIR of the caller's choosing, standing in for the
# tmpfs these dev boxes use. If the gate passes it through, cargo-mutants copies
# the tree and runs thousands of temp-DB tests on a RAM disk — which on 2026-08-01
# filled `/dev/shm` to 100% with ~3900 orphaned dirs from SIGKILLed runs and made
# UNRELATED tests fail for want of space.
if [ "$LAST_TMPDIR_WITNESS" = "<never-invoked>" ]; then
  echo "❌ T9 gate owns its scratch dir (cargo-mutants was never invoked)"
  FAILED=$((FAILED + 1))
elif [ "$LAST_TMPDIR_WITNESS" = "<unset>" ] \
  || case "$LAST_TMPDIR_WITNESS" in *ramdisk-pretend) true ;; *) false ;; esac \
  || case "$LAST_TMPDIR_WITNESS" in "$LAST_FIXTURE_ROOT"/*) true ;; *) false ;; esac; then
  echo "❌ T9 gate owns its scratch dir, OUTSIDE the copied tree (got: $LAST_TMPDIR_WITNESS)"
  FAILED=$((FAILED + 1))
else
  echo "✅ T9 gate owns its scratch dir ($LAST_TMPDIR_WITNESS)"
  PASS=$((PASS + 1))
fi

# ── SHARDING (bd PRRO_GATE-a0d) ───────────────────────────────────────────────
#
# CI splits the diff's mutants over parallel legs (`MUTATION_SHARD=k/n`) so the gate
# fits a time budget. A shard is a new way to test NOTHING and report OK, so each of
# those ways is pinned here. `check` asserts a fact about the LAST run_case.
check() {
  local name="$1"; shift
  if "$@"; then
    echo "✅ $name"
    PASS=$((PASS + 1))
  else
    echo "❌ $name"
    printf '%s\n' "$LAST_OUT" | sed 's/^/    | /'
    FAILED=$((FAILED + 1))
  fi
}
argv_has()  { case "$LAST_ARGV_WITNESS" in *"$1"*) true ;; *) false ;; esac; }
out_has()   { case "$LAST_OUT" in *"$1"*) true ;; *) false ;; esac; }
never_ran() { [ "$LAST_ARGV_WITNESS" = "<never-invoked>" ]; }

# T13 — the shard spec must actually REACH cargo-mutants. A gate that accepted the
# variable and then ran the whole diff in every leg would be correct but useless; one
# that dropped it in some legs would leave mutants untested.
run_case "T13 MUTATION_SHARD=1/3 -> gate PASSES" 0 clean "" "" live "MUTATION_SHARD=1/3 MUTATION_SELECT=0"
check    "T13 ...and '--shard 1/3' reached cargo-mutants" argv_has "--shard 1/3"
run_case "T13b no MUTATION_SHARD -> gate PASSES" 0 clean "" "" live "MUTATION_SELECT=0"
check    "T13b ...and NO '--shard' reached cargo-mutants (unsharded stays unsharded)" \
  bash -c '! case "$1" in *--shard*) true ;; *) false ;; esac' _ "$LAST_ARGV_WITNESS"

# T14 — a malformed spec is a usage error, never "run nothing and pass".
for bad in "3/3" "4/3" "x/2" "2" "1/0" "-1/2" "1/2/3"; do
  run_case "T14 MUTATION_SHARD='$bad' -> refuses (usage)" 2 clean "" "" live "MUTATION_SHARD=$bad"
  check    "T14 ...'$bad' never reached cargo-mutants" never_ran
done

# T15 — a genuinely EMPTY shard (more legs than mutants) passes, and says why.
run_case "T15 empty shard, diff has mutants elsewhere -> gate PASSES" 0 clean "" "" live \
  "MUTATION_SHARD=2/3 TEETH_SHARD_LIST=0"
check    "T15 ...and the output names it as an EMPTY shard" out_has "is EMPTY"

# T16 — `--list --shard` ERRORED. That must not read as "empty shard": it is the exact
# fail-open shape of the three-week vacuity, relocated into the new code path.
run_case "T16 '--list --shard' errors -> refuses (not an empty shard)" 5 clean "" "" live \
  "MUTATION_SHARD=2/3 TEETH_SHARD_LIST=fail"
check    "T16 ...and nothing was run" never_ran

# T17 — `plan` prints the mutant count CI sizes its matrix from, and runs nothing.
run_case "T17 plan -> exits 0" 0 clean "" "" live "" plan
check    "T17 ...prints 'mutants=1'" out_has "mutants=1"
check    "T17 ...and runs no mutant" never_ran
# T17b/c — what the CI round's key is made of (carry_over.py): left behind when asked for, and
# not when the tool failed to list the mutants (no key then = a full round).
PLAN_DIR="$(mktemp -d)"
run_case "T17b plan with MUTATION_PLAN_DIR -> exits 0" 0 clean "" "" live "MUTATION_PLAN_DIR=$PLAN_DIR/b" plan
check    "T17b ...prints 'mutants=1' as before" out_has "mutants=1"
check    "T17b ...left the diff --in-diff was given" grep -q '^+++ b/prro/src/a.rs' "$PLAN_DIR/b/diff"
check    "T17b ...and the mutant list" grep -qx 'prro/src/a.rs:1:1: replace x with y' "$PLAN_DIR/b/mutants"
check    "T17b ...and the tool's version" grep -qx 'cargo-mutants 27.1.0' "$PLAN_DIR/b/version"
run_case "T17c plan, the tool fails to list -> still sizes the matrix" 0 clean "" "" live \
  "MUTATION_PLAN_DIR=$PLAN_DIR/c TEETH_LIST_FAILS=1" plan
check    "T17c ...and leaves nothing to make a key from" test ! -e "$PLAN_DIR/c"
rm -rf "$PLAN_DIR"

# T18 — sharding a `full` baseline refresh would write a PARTIAL committed baseline.
run_case "T18 MUTATION_SHARD with mode=full -> refuses (usage)" 2 clean "" "" live "MUTATION_SHARD=0/2" full

# T19 — the base ref must RESOLVE. `git diff <missing ref>` fails, and the gate used to
# swallow that (`|| true`) into an empty diff -> "nothing to mutate" -> exit 0.
run_case "T19 MUTATION_BASE does not resolve -> refuses" 2 clean "" "" live "MUTATION_BASE=refs/does/not/exist"
check    "T19 ...and nothing was run" never_ran

# ── PER-MUTANT TEST SELECTION (bd PRRO_GATE-a0d) ─────────────────────────────────
# The selection may make a mutant look like a survivor (its killer was not selected); it
# must never make the gate pass or fail differently from the full suite. Pinned here.
list_has() { case "$LAST_LIST_WITNESS" in *"$1"*) true ;; *) false ;; esac; }
argv_last() { printf '%s\n' "$LAST_ARGV_WITNESS" | tail -1; }

# S1 — the selection reaches cargo-mutants: the target that names the mutated module, not
# the one that does not, and the mutant by exact name.
run_case "S1 selection on, clean -> gate PASSES" 0 clean ""
check    "S1 ...the selected target reached cargo-mutants" argv_has "--cargo-arg=--test=t_a"
check    "S1 ...the unrelated target did not" bash -c '! case "$1" in *t_other*) true ;; *) false ;; esac' _ "$LAST_ARGV_WITNESS"
check    "S1 ...and the mutant was named exactly (--re ^…$)" argv_has '--re ^prro/src/a\.rs:1:1: replace x with y$'
# S2 — a SELECTION GAP: missed on the selected tests, killed by the full suite. The verdict is
# the full suite's, and the gap is reported (that is the selection rule's ongoing validation).
run_case "S2 selection gap -> full-suite verdict (caught) -> gate PASSES" 0 gap ""
check    "S2 ...reported as a selection gap" out_has "selection gap"
check    "S2 ...and the re-run was the FULL suite (no --cargo-arg)" bash -c '! case "$1" in *--cargo-arg*) true ;; *) false ;; esac' _ "$(argv_last)"
# S3 — a real survivor survives the full-suite re-run too: RED, as on the unselected path.
run_case "S3 survivor confirmed on the full suite -> RED" 1 survivor ""
check    "S3 ...it first ran on its selected tests" argv_has "--cargo-arg=--test=t_a"
check    "S3 ...and the confirming run was the FULL suite" bash -c '! case "$1" in *--cargo-arg*) true ;; *) false ;; esac' _ "$(argv_last)"
# S11 — a mutant that HANGS its selected tests (TIMEOUT) is NOT re-run on the full suite: the
# full suite contains those tests, so the re-run can only say "timeout" or "caught", never
# "missed" — it cannot change the verdict, and it costs the full-suite timeout (about an hour
# in CI; it pushed two legs of #510 past their limit). The gate passes on the selected verdict.
run_case "S11 timeout on the selected tests -> gate PASSES" 0 hang ""
check    "S11 ...counted as a timeout" out_has "1 timeout"
check    "S11 ...named as not re-run" out_has "timeout (not re-run"
check    "S11 ...and there was NO full-suite run (the last run is the selected one)" bash -c 'case "$1" in *--cargo-arg=--test=t_a*) true ;; *) false ;; esac' _ "$(argv_last)"
# S12 — a survivor the baseline already ACCEPTS is NOT re-run on the full suite: it is not a
# NEW survivor whatever the full suite says, so the re-run cannot change pass/fail, and it costs
# a whole full-suite run per accepted mutant (it cancelled three legs of #667 at their limit).
# S3 above is the same survivor with an empty baseline: still confirmed on the full suite, RED.
run_case "S12 accepted survivor on the selected tests -> gate PASSES" 0 survivor 'prro/src/a.rs:1:1: replace x with y
'
check    "S12 ...named as not re-run" out_has "accepted survivor (not re-run"
check    "S12 ...and there was NO full-suite run (the last run is the selected one)" bash -c 'case "$1" in *--cargo-arg=--test=t_a*) true ;; *) false ;; esac' _ "$(argv_last)"
check    "S12 ...and nothing is counted as re-run" out_has "(0 re-run on the full suite)"
# S4 — a run that reports a verdict for a mutant it was NOT asked about leaves the assigned
# one untested. Never "nothing survived".
run_case "S4 verdicts for a different mutant than assigned -> refuses" 6 dropped ""
# S8 — a stray struct-field mutant (not pinnable by --re) next to the assigned one: allowed,
# and its verdict is not this run's to count.
run_case "S8 stray struct-field mutant from an unpinnable --re -> gate PASSES" 0 stray_field ""
check    "S8 ...and the mutants were pinned by a synthetic diff of their lines" argv_has "--in-diff /"
# S5 — MUTATION_SELECT=0 is the old behaviour: no target selection anywhere.
run_case "S5 MUTATION_SELECT=0 -> gate PASSES" 0 clean "" "" live "MUTATION_SELECT=0"
check    "S5 ...and no --cargo-arg reached cargo-mutants" bash -c '! case "$1" in *--cargo-arg*) true ;; *) false ;; esac' _ "$LAST_ARGV_WITNESS"
run_case "S5b MUTATION_SELECT=2 -> refuses (usage)" 2 clean "" "" live "MUTATION_SELECT=2"
# S6 — sharded + selected: the leg's mutants come from `--list --shard k/n`.
run_case "S6 selection + MUTATION_SHARD=1/3 -> gate PASSES" 0 clean "" "" live "MUTATION_SHARD=1/3"
check    "S6 ...the leg's list was asked for shard 1/3" list_has "--shard 1/3"
check    "S6 ...and the run named the leg's mutant" argv_has "--re ^prro/src/a"
# S9 — in place (what CI runs): cargo-mutants refuses a worker count with --in-place, so the
# selected and the re-run invocations must carry --in-place and no -j.
TEETH_COMMIT_CHANGE=1 run_case "S9 MUTATION_IN_PLACE=1 -> gate PASSES" 0 clean "" "" live "MUTATION_IN_PLACE=1"
check    "S9 ...ran in place" argv_has "--in-place"
check    "S9 ...without a worker count" bash -c '! case "$1" in *"-j "*|*--jobs*) true ;; *) false ;; esac' _ "$LAST_ARGV_WITNESS"
TEETH_COMMIT_CHANGE=1 run_case "S9b MUTATION_IN_PLACE=1, a selection gap -> full-suite re-run in place -> PASSES" 0 gap "" "" live "MUTATION_IN_PLACE=1"
check    "S9b ...the re-run ran in place too" bash -c 'case "$1" in *--in-place*) true ;; *) false ;; esac' _ "$(argv_last)"
# S10 — colours forced, as GitHub Actions does (CARGO_TERM_COLOR=always): the names the
# gate pins runs by must be plain, or nothing matches and every leg fails (#468).
run_case "S10 CARGO_TERM_COLOR=always -> gate PASSES" 0 clean "" "" live "CARGO_TERM_COLOR=always"
check    "S10 ...the run was pinned by the plain name" argv_has '--re ^prro/src/a\.rs:1:1: replace x with y$'
TEETH_COMMIT_CHANGE=1 run_case "S10b CARGO_TERM_COLOR=always, sharded, in place (the CI leg) -> gate PASSES" 0 clean "" "" live "CARGO_TERM_COLOR=always MUTATION_IN_PLACE=1 MUTATION_SHARD=0/1"
# S7 — the analysis cannot run: fall back to the FULL suite, never to fewer tests.
TEETH_NO_SELECTOR=1 run_case "S7 selector missing -> full suite -> gate PASSES" 0 clean ""
check    "S7 ...said so" out_has "falling back to the full suite"
check    "S7 ...and ran without --cargo-arg" bash -c '! case "$1" in *--cargo-arg*) true ;; *) false ;; esac' _ "$LAST_ARGV_WITNESS"

# ── K1: the shared release-trust crate ───────────────────────────────────────────
# The self-update's trust check and download moved out of prro/src into
# prro-release-trust/src. It stays under this gate: its source is in the diff, and its mutants
# run prro's tests as well as its own (cargo-mutants would test them with their own package's
# tests only, and most of the tests that pin that code are prro's). A run without it is
# invoked exactly as before.
TEETH_TRUST_DIFF=1 run_case "K1a trust-crate mutant, unselected -> gate PASSES" 0 trust "" "" live "MUTATION_SELECT=0"
check    "K1a ...its run had prro's tests too" argv_has "--test-package=prro --test-package=prro-release-trust"
TEETH_TRUST_DIFF=1 run_case "K1b trust-crate mutant, selected -> gate PASSES" 0 trust ""
check    "K1b ...its run had prro's tests too" argv_has "--test-package=prro --test-package=prro-release-trust"
run_case "K1c no trust-crate source in the diff -> gate PASSES" 0 clean ""
check    "K1c ...and no --test-package reached cargo-mutants" bash -c '! case "$1" in *--test-package*) true ;; *) false ;; esac' _ "$LAST_ARGV_WITNESS"

# ── K2: the update service ──────────────────────────────────────────────────────────
# prro-updater/src is under this gate too, and its mutants run ITS tests (it never depends on
# prro; no prro test reaches it). Once a --test-package is named it is the whole list for the
# run, so a prro mutant in the same run keeps prro's tests — named once, also beside the shared
# crate's list. Each check below was seen RED with its line of run.sh removed.
not_argv() { ! case "$LAST_ARGV_WITNESS" in *"$1"*) true ;; *) false ;; esac; }
TEETH_UPDATER_DIFF=1 TEETH_NO_PRRO_CHANGE=1 run_case "K2a updater-only diff, unselected -> gate PASSES" 0 updater "" "" live "MUTATION_SELECT=0"
check    "K2a ...the updater's source reached cargo-mutants" bash -c '[ "$1" != "<never-invoked>" ]' _ "$LAST_ARGV_WITNESS"
check    "K2a ...its run named the updater's tests" argv_has "--test-package=prro-updater"
check    "K2a ...and not prro's (no prro mutant beside it)" not_argv "--test-package=prro "
TEETH_UPDATER_DIFF=1 run_case "K2b prro + updater diff, unselected -> gate PASSES" 0 updater "" "" live "MUTATION_SELECT=0"
check    "K2b ...its run named prro's tests and the updater's" argv_has "--test-package=prro --test-package=prro-updater"
TEETH_UPDATER_DIFF=1 TEETH_TRUST_DIFF=1 run_case "K2c prro + shared crate + updater diff, unselected -> gate PASSES" 0 updater "" "" live "MUTATION_SELECT=0"
check    "K2c ...prro's tests named once, then the shared crate's and the updater's" argv_has "--test-package=prro --test-package=prro-release-trust --test-package=prro-updater "
TEETH_UPDATER_DIFF=1 run_case "K2d updater mutant, selected -> gate PASSES" 0 updater ""
check    "K2d ...its group named the updater's tests" argv_has "--test-package=prro-updater"
check    "K2d ...and not prro's" not_argv "--test-package=prro "
TEETH_UPDATER_DIFF=1 run_case "K2e prro + updater mutants in one group, selected -> gate PASSES" 0 updater_mix ""
check    "K2e ...the group named prro's tests and the updater's" argv_has "--test-package=prro --test-package=prro-updater"
TEETH_UPDATER_DIFF=1 TEETH_TRUST_DIFF=1 run_case "K2f prro + shared-crate + updater mutants in one group, selected -> gate PASSES" 0 updater_mix3 ""
check    "K2f ...prro's tests named once" argv_has "--test-package=prro --test-package=prro-release-trust --test-package=prro-updater "

# ── A REPEAT ROUND: may the legs that passed be carried over? ───────────────────────
# The rules, the scripts around them and the workflow's verdict have their own teeth; their
# counts are added here. No tally, or a tally of nothing, is a failure.
CO_RC=0
CO_OUT="$(python3 "$REAL_DIR/carry_over_teeth.py" 2>&1)" || CO_RC=$?
printf '%s\n' "$CO_OUT"
if [[ "$CO_OUT" =~ carry-over\ teeth:\ ([1-9][0-9]*)\ passed,\ ([0-9]+)\ failed ]]; then
  PASS=$((PASS + BASH_REMATCH[1]))
  FAILED=$((FAILED + BASH_REMATCH[2]))
  if [ "$CO_RC" -ne 0 ] && [ "${BASH_REMATCH[2]}" -eq 0 ]; then FAILED=$((FAILED + 1)); fi
else
  echo "❌ the carry-over teeth (carry_over_teeth.py) gave no result (exit $CO_RC)"
  FAILED=$((FAILED + 1))
fi

echo "── mutation-gate teeth: $PASS passed, $FAILED failed ──"
[ "$FAILED" -eq 0 ]
