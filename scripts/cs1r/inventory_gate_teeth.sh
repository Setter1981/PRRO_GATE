#!/usr/bin/env bash
# CS-1R R1.2 — TEETH for the inventory gate (scripts/cs1r/inventory_gate.sh).
#
# Proves the gate BITES on real defects — for the RIGHT reason — and that the
# registry rules which stop the "prune after every merge" carousel do not weaken
# removal detection. Each case builds a throwaway git fixture (base commit + head
# working tree, both minted by the REAL scripts/cs1r/inventory.py into the sharded
# layout) and runs the REAL `inventory_gate.sh --pr <base>` with a STUB
# `cargo nextest list` that returns the head test set. The LOGIC under test is the
# real script, verbatim; only the INPUTS are synthetic.
#
# A case passes only if the exit code matches AND the gate's output contains the
# expected text — a RED for the wrong reason is a false tooth. (The pre-sharding
# version checked the exit code alone, and its "replacement missing" case went RED
# on an unregistered removal: its registry rows named module `prro` while the
# fixture's binary is `prro::alpha`.)
#
# Test names in a set: `name` is active, `name!` is `#[ignore]`d; `lib:mod::path::name` is a
# unit test of the `prro` LIB binary (sharded per module file); `gone:name` is in the
# integration binary `prro::gone` (its source file rust/prro/tests/gone.rs is made by the
# `moved_out*` hooks); anything else is in the integration binary `prro::alpha`.
#
# Every fixture declares ONE out-of-workspace package, `windows/demo-tool`
# (docs/cs1r/inventory/out_of_workspace_packages.txt); the stub cargo answers a listing in
# that folder with the binary `demo-tool::check` holding $PKG_TESTS (default `ok_t`).
#
# Run: scripts/cs1r/inventory_gate_teeth.sh   (from anywhere in the repo; no cargo)
set -euo pipefail

REAL_SCRIPTS="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
PASS=0
FAILED=0
INV=docs/cs1r/inventory

# JSON for `cargo nextest list --message-format json` from a space-separated test list.
json_of() {
  local names="$1" tc="" lc="" gc="" n ig
  for n in $names; do
    ig=false
    case "$n" in *!) ig=true; n="${n%!}" ;; esac
    case "$n" in
      lib:*)  lc="$lc\"${n#lib:}\":{\"ignored\":$ig}," ;;
      gone:*) gc="$gc\"${n#gone:}\":{\"ignored\":$ig}," ;;
      *)      tc="$tc\"$n\":{\"ignored\":$ig}," ;;
    esac
  done
  tc="${tc%,}"
  lc="${lc%,}"
  gc="${gc%,}"
  printf '{"rust-suites":{"prro::alpha":{"package-name":"prro","binary-id":"prro::alpha","testcases":{%s}},' "$tc"
  printf '"prro::gone":{"package-name":"prro","binary-id":"prro::gone","testcases":{%s}},' "$gc"
  printf '"prro":{"package-name":"prro","binary-id":"prro","testcases":{%s}}}}' "$lc"
}

# The declared out-of-workspace package's own listing (`cargo nextest list` in its folder).
pkg_json_of() {
  local tc="" n
  for n in $1; do tc="$tc\"$n\":{\"ignored\":false},"; done
  printf '{"rust-suites":{"demo-tool::check":{"package-name":"demo-tool","binary-id":"demo-tool::check","testcases":{%s}}}}' "${tc%,}"
}
PKG_TESTS="ok_t"

mint() { # mint <json>: the real mint, into the fixture's working tree
  python3 scripts/cs1r/inventory.py mint-manifest test-support < "$1" > /dev/null
  python3 scripts/cs1r/inventory.py mint-manifest live-dps < "$1" > /dev/null
  python3 scripts/cs1r/inventory.py mint-sources > /dev/null
}

# ── fixture hooks: post_base_<hook> runs before the base commit, post_head_<hook>
#    after the head mint (both inside the fixture repo) ────────────────────────
post_head_drift_row() {
  printf 'test-support\tprro\tprro::alpha\tghost_drift\tfalse\n' >> "$INV/manifests/test-support/prro/alpha.tsv"
}
post_head_unrecorded_source() {
  mkdir -p rust/prro/tests
  printf '#[test]\nfn added_after_the_mint() {}\n' > rust/prro/tests/alpha.rs
}
post_base_source_hash_drift() {
  mkdir -p rust/prro/tests
  printf '#[test]\nfn keep_a() {}\n' > rust/prro/tests/alpha.rs
  python3 scripts/cs1r/inventory.py mint-sources > /dev/null
}
post_head_source_hash_drift() {
  printf '// edited after the mint\n' >> rust/prro/tests/alpha.rs
}
post_head_misplaced_shard() {
  mv "$INV/manifests/test-support/prro/alpha.tsv" "$INV/manifests/test-support/prro/beta.tsv"
}
post_head_unrecorded_src_file() { # a NEW production file with inline tests, not minted
  mkdir -p rust/prro/src
  printf '#[cfg(test)]\nmod tests {\n    #[test]\n    fn t() {}\n}\n' > rust/prro/src/unrecorded.rs
}
post_base_edited_src_file() { # a recorded production file, edited after the head mint
  mkdir -p rust/prro/src
  printf 'pub fn hot() {}\n#[cfg(test)]\nmod tests {}\n' > rust/prro/src/hot.rs
  python3 scripts/cs1r/inventory.py mint-sources > /dev/null
}
post_head_edited_src_file() {
  printf 'pub fn another_pr_edited_this() {}\n' >> rust/prro/src/hot.rs
}
post_head_stale_lib_mint() { # unit tests changed, the manifests NOT re-minted
  python3 scripts/cs1r/inventory.py mint-manifest test-support < base.json > /dev/null
  python3 scripts/cs1r/inventory.py mint-manifest live-dps < base.json > /dev/null
}
post_head_lib_single_shard() { # the pre-module layout: all lib rows in one prro.tsv
  cat "$INV"/manifests/test-support/prro/lib/svc/inline.tsv "$INV"/manifests/test-support/prro/lib/net.tsv \
    > "$INV/manifests/test-support/prro.tsv"
  rm -rf "$INV/manifests/test-support/prro/lib"
}
# A test file and the helper module it includes, both moved out of the workspace in the head.
make_gone_files() {
  mkdir -p rust/prro/tests/gone_fake
  printf 'mod gone_fake;\n#[test]\nfn g1() {}\n#[test]\nfn g2() {}\n' > rust/prro/tests/gone.rs
  printf 'pub fn helper() {}\n' > rust/prro/tests/gone_fake/mod.rs
}
post_base_moved_out() {
  make_gone_files
  python3 scripts/cs1r/inventory.py mint-sources > /dev/null
}
post_head_moved_out() {
  rm -rf rust/prro/tests/gone.rs rust/prro/tests/gone_fake
  python3 scripts/cs1r/inventory.py mint-sources > /dev/null
}
post_base_moved_out_referenced() { # ...but another test file still includes the helper
  make_gone_files
  printf 'mod gone_fake;\n#[test]\nfn stays() {}\n' > rust/prro/tests/still.rs
  python3 scripts/cs1r/inventory.py mint-sources > /dev/null
}
post_head_moved_out_referenced() { post_head_moved_out; }
post_base_helper_kept() { # the helper stays in the head
  make_gone_files
  python3 scripts/cs1r/inventory.py mint-sources > /dev/null
}
post_base_removed_src_file() { # a production file with inline tests, removed in the head
  mkdir -p rust/prro/src
  printf 'pub fn hot() {}\n#[cfg(test)]\nmod tests {}\n' > rust/prro/src/hot.rs
  python3 scripts/cs1r/inventory.py mint-sources > /dev/null
}
post_head_removed_src_file() {
  rm rust/prro/src/hot.rs
  python3 scripts/cs1r/inventory.py mint-sources > /dev/null
}
post_base_legacy_base() { # the base predates the sharding: legacy flat files only
  python3 scripts/cs1r/inventory.py cat-manifest test-support > "$INV/manifest.test-support.tsv"
  python3 scripts/cs1r/inventory.py cat-manifest live-dps > "$INV/manifest.live-dps.tsv"
  python3 scripts/cs1r/inventory.py cat-sources > "$INV/source_files.sha256"
  rm -rf "$INV/manifests" "$INV/sources"
}

# run_case NAME EXPECT_RC EXPECT_TEXT HEAD_TESTS BASE_TESTS HEAD_REGISTRY BASE_REGISTRY [HOOK]
run_case() {
  local name="$1" expect="$2" want="$3" head_tests="$4" base_tests="$5" head_reg="$6" base_reg="$7" hook="${8:-}"
  local R; R="$(mktemp -d)"
  mkdir -p "$R/scripts/cs1r" "$R/$INV" "$R/rust" "$R/bin"
  cp "$REAL_SCRIPTS/inventory_gate.sh" "$REAL_SCRIPTS/inventory.py" "$REAL_SCRIPTS/nextest_manifest.py" \
     "$REAL_SCRIPTS/source_inventory.py" "$R/scripts/cs1r/"

  json_of "$head_tests" > "$R/head.json"
  json_of "$base_tests" > "$R/base.json"
  pkg_json_of "$PKG_TESTS" > "$R/pkg.json"

  # STUB cargo: live `nextest list` == the HEAD test set (both profiles); in the declared
  # out-of-workspace package's folder, that package's listing.
  printf '#!/usr/bin/env bash\ncase "$PWD" in */windows/demo-tool) cat "%s" ;; *) cat "%s" ;; esac\n' \
    "$R/pkg.json" "$R/head.json" > "$R/bin/cargo"
  chmod +x "$R/bin/cargo"
  mkdir -p "$R/windows/demo-tool"
  printf '# the fixture package\n' > "$R/windows/demo-tool/README"
  printf '# declared\nwindows/demo-tool\n' > "$R/$INV/out_of_workspace_packages.txt"

  (
    cd "$R"
    git init -q
    git config user.email t@t; git config user.name t
    mint base.json
    printf '%b' "$base_reg" > "$INV/superseded_removals.tsv"
    if declare -F "post_base_$hook" > /dev/null; then "post_base_$hook"; fi
    git add -A; git commit -qm base
    git rev-parse HEAD > .base_sha
    mint head.json
    printf '%b' "$head_reg" > "$INV/superseded_removals.tsv"
    if declare -F "post_head_$hook" > /dev/null; then "post_head_$hook"; fi
  )

  local base_sha; base_sha="$(cat "$R/.base_sha")"
  local rc=0
  ( cd "$R" && CARGO="$R/bin/cargo" bash scripts/cs1r/inventory_gate.sh --pr "$base_sha" ) \
    > "$R/out.log" 2>&1 || rc=$?

  if [ "$rc" -eq "$expect" ] && grep -qF -- "$want" "$R/out.log"; then
    echo "✅ $name (exit $rc == expected $expect; says: $want)"
    PASS=$((PASS + 1))
  else
    echo "❌ $name (exit $rc, expected $expect with: $want)"
    sed 's/^/    | /' "$R/out.log"
    FAILED=$((FAILED + 1))
  fi
  rm -rf "$R"
}

EMPTY='# empty\n'
# One registry row; the module is the fixture's binary-id, so the row really matches.
reg_row() { printf '# reg\nprro::alpha\t%s\tprro::alpha\t%s\t%s\n' "$1" "$2" "${3:-adjudicated}"; }
PASSED="CS-1R R1.2 inventory gate PASSED"

run_case "T1 empty registry + zero removals -> PASS" 0 "$PASSED" \
  "keep_a keep_b" "keep_a keep_b" "$EMPTY" "$EMPTY"

# A valid non-empty registry (registers `also_removed`, a real removal whose replacement
# exists) so the RED is unambiguously the UNregistered removal of `removable_x` (2a).
run_case "T2 unregistered removal -> RED" 1 "NOT in supersession registry (test-support)" \
  "keep_a" "keep_a removable_x also_removed" "$(reg_row also_removed keep_a)" "$EMPTY"

run_case "T3 registry row naming a test that still exists -> RED" 1 "naming a test that still EXISTS in the PR" \
  "keep_a keep_b" "keep_a keep_b" "$(reg_row keep_b keep_a)" "$EMPTY"

run_case "T4 pending removal, replacement missing -> RED" 1 "whose replacement test does not exist" \
  "keep_a" "keep_a removable_x" "$(reg_row removable_x ghost_replacement)" "$EMPTY"

run_case "T5 live/committed manifest drift -> RED" 1 'live `nextest list` != committed manifest (test-support)' \
  "keep_a keep_b" "keep_a keep_b" "$EMPTY" "$EMPTY" drift_row

run_case "T6 source test file not recorded -> RED" 1 "NEW source test file not in committed manifest" \
  "keep_a" "keep_a" "$EMPTY" "$EMPTY" unrecorded_source

run_case "T7 source test file hash mismatch -> RED" 1 "CONTENT drifted (sha mismatch)" \
  "keep_a" "keep_a" "$EMPTY" "$EMPTY" source_hash_drift

run_case "T8 rows in the wrong shard file (concatenation still equal) -> RED" 1 "manifest shard layout != mint (test-support)" \
  "keep_a keep_b" "keep_a keep_b" "$EMPTY" "$EMPTY" misplaced_shard

# The carousel fix: a row whose removal is ALREADY in the base (merged earlier) stays
# GREEN — no pruning after a merge. (The pre-sharding gate called this row STALE.)
run_case "T9 already-applied row inherited from the base -> PASS" 0 "0 pending, 1 applied, 0 applied flag flip" \
  "keep_a" "keep_a" "$(reg_row gone_x keep_a)" "$(reg_row gone_x keep_a)"

run_case "T10 already-applied #[ignore] flip inherited from the base -> PASS" 0 "0 pending, 0 applied, 1 applied flag flip" \
  "keep_a flip_x" "keep_a flip_x" "$(reg_row flip_x flip_x)" "$(reg_row flip_x flip_x)"

run_case "T11 pending un-#[ignore] with its own row -> PASS" 0 "1 pending, 0 applied, 0 applied flag flip" \
  "keep_a flip_x" "keep_a flip_x!" "$(reg_row flip_x flip_x)" "$EMPTY"

# An inherited flip row must not pre-approve the NEXT flip of the same test.
run_case "T12 re-#[ignore] covered only by the inherited flip row -> RED" 1 "registered only by a row INHERITED from the base registry" \
  "keep_a flip_x!" "keep_a flip_x" "$(reg_row flip_x flip_x)" "$(reg_row flip_x flip_x)"

run_case "T13 base in the legacy flat layout, no removal -> PASS" 0 "base read from the legacy flat file" \
  "keep_a keep_b" "keep_a keep_b" "$EMPTY" "$EMPTY" legacy_base

run_case "T14 base in the legacy flat layout, unregistered removal -> RED" 1 "NOT in supersession registry (test-support)" \
  "keep_a" "keep_a removable_x" "$EMPTY" "$EMPTY" legacy_base

run_case "T15 NEW self-replacing row for an unchanged test -> RED" 1 "naming a test that still EXISTS in the PR" \
  "keep_a keep_b" "keep_a keep_b" "$(reg_row keep_b keep_b)" "$EMPTY"

# ── production source files: presence only; lib unit tests: one shard per module file ──
run_case "T16 new src file with inline tests, not recorded -> RED" 1 \
  "NEW source test file not in committed manifest — add it in this PR: rust/prro/src/unrecorded.rs" \
  "keep_a" "keep_a" "$EMPTY" "$EMPTY" unrecorded_src_file

# What lets two PRs edit one hot production file: its shard records presence, not content.
run_case "T17 recorded src file edited after the mint -> PASS" 0 "$PASSED" \
  "keep_a" "keep_a" "$EMPTY" "$EMPTY" edited_src_file

# ...and why that loses nothing: a src file's TESTS are pinned row by row by control (1).
run_case "T18 unit test added in a src file, manifests not re-minted -> RED (control 1)" 1 \
  $'+test-support\tprro\tprro\tsvc::inline::tests::new_unit\tfalse' \
  "keep_a lib:svc::inline::tests::a lib:svc::inline::tests::new_unit" "keep_a lib:svc::inline::tests::a" \
  "$EMPTY" "$EMPTY" stale_lib_mint

run_case "T19 lib unit test removed without registration -> RED" 1 $'prro\tsvc::inline::tests::old_unit' \
  "keep_a lib:svc::inline::tests::a" "keep_a lib:svc::inline::tests::a lib:svc::inline::tests::old_unit" \
  "$EMPTY" "$EMPTY"

run_case "T20 lib tests of two module files -> two shards + the integration one" 0 "live == committed (3 tests in 3 shards)" \
  "keep_a lib:svc::inline::tests::a lib:net::tests::b" "keep_a lib:svc::inline::tests::a lib:net::tests::b" \
  "$EMPTY" "$EMPTY"

run_case "T21 lib rows in one prro.tsv (the pre-module layout) -> RED" 1 "manifest shard layout != mint (test-support)" \
  "keep_a lib:svc::inline::tests::a lib:net::tests::b" "keep_a lib:svc::inline::tests::a lib:net::tests::b" \
  "$EMPTY" "$EMPTY" lib_single_shard

# ── tests moved OUT of the workspace (2026-12-15): a declared package, source files, helpers ──
# The shape of the WebCheck import's removal: test file gone.rs (prro::gone: g1, g2) and the
# helper it includes, gone_fake/mod.rs, both deleted; g1 replaced in the workspace (new_a), g2
# in the declared package windows/demo-tool; the helper named by a path row.
ROW_G1='prro::gone\tg1\tprro::alpha\tnew_a\tmoved to alpha\n'
ROW_G2='prro::gone\tg2\twindows/demo-tool@demo-tool::check\tok_t\tmoved out of the workspace\n'
ROW_HELPER='rust/prro/tests/gone_fake/mod.rs\t-\t-\t-\thelper of gone.rs, no test of its own\n'
MOVED_OUT="# reg\n$ROW_G1$ROW_G2$ROW_HELPER"

run_case "T22 moved out: file + helper deleted, every test registered (one out-of-workspace) -> PASS" 0 \
  "(1 added, 2 superseded" \
  "keep_a new_a" "keep_a gone:g1 gone:g2" "$MOVED_OUT" "$EMPTY" moved_out

run_case "T22b moved out: the source inventory names what vanished and why it may" 0 \
  "only registered removals: rust/prro/tests/gone.rs (2 tests registered); rust/prro/tests/gone_fake/mod.rs (helper, registered)" \
  "keep_a new_a" "keep_a gone:g1 gone:g2" "$MOVED_OUT" "$EMPTY" moved_out

run_case "T23 moved out, a registry row dropped -> RED" 1 "NOT in supersession registry (test-support)" \
  "keep_a new_a" "keep_a gone:g1 gone:g2" "# reg\n$ROW_G1$ROW_HELPER" "$EMPTY" moved_out

run_case "T24 moved out, plus a stale row for a test that still exists -> RED" 1 "naming a test that still EXISTS in the PR" \
  "keep_a new_a" "keep_a gone:g1 gone:g2" "$MOVED_OUT"'prro::alpha\tkeep_a\tprro::alpha\tnew_a\tstale\n' "$EMPTY" moved_out

run_case "T25 moved out, an in-workspace replacement that does not exist -> RED" 1 \
  "supersession replacement 'prro::alpha::ghost' (retiring 'prro::gone::g1') not found in the committed manifests" \
  "keep_a new_a" "keep_a gone:g1 gone:g2" \
  "# reg\n"'prro::gone\tg1\tprro::alpha\tghost\tx\n'"$ROW_G2$ROW_HELPER" "$EMPTY" moved_out

run_case "T26 moved out, a replacement the declared package's listing lacks -> RED" 1 \
  "supersession replacement 'demo-tool::check::missing_t' (retiring 'prro::gone::g2') not found in the listing of the declared package windows/demo-tool" \
  "keep_a new_a" "keep_a gone:g1 gone:g2" \
  "# reg\n$ROW_G1"'prro::gone\tg2\twindows/demo-tool@demo-tool::check\tmissing_t\tx\n'"$ROW_HELPER" "$EMPTY" moved_out

run_case "T27 moved out, a replacement in a package that is not declared -> RED" 1 \
  "'windows/other' (row retiring 'prro::gone::g2') is not a declared out-of-workspace package" \
  "keep_a new_a" "keep_a gone:g1 gone:g2" \
  "# reg\n$ROW_G1"'prro::gone\tg2\twindows/other@other::check\tok_t\tx\n'"$ROW_HELPER" "$EMPTY" moved_out

run_case "T28 a source file removed while one of its tests has no row -> RED" 1 \
  "rust/prro/tests/gone.rs: prro::gone::g2" \
  "keep_a new_a" "keep_a gone:g1 gone:g2" "# reg\n$ROW_G1$ROW_HELPER" "$EMPTY" moved_out

run_case "T29 the helper removed while a remaining test file still includes it -> RED" 1 \
  "rust/prro/tests/gone_fake/mod.rs: still included by rust/prro/tests/still.rs" \
  "keep_a new_a" "keep_a gone:g1 gone:g2" "$MOVED_OUT" "$EMPTY" moved_out_referenced

run_case "T30 the helper removed with no path row naming it -> RED" 1 \
  "rust/prro/tests/gone_fake/mod.rs: held no listed test, and no NEW registry row names it" \
  "keep_a new_a" "keep_a gone:g1 gone:g2" "# reg\n$ROW_G1$ROW_G2" "$EMPTY" moved_out

run_case "T31 a path row naming a helper that still exists -> RED" 1 "registry rows naming a source file that still EXISTS" \
  "keep_a" "keep_a" "# reg\n$ROW_HELPER" "$EMPTY" helper_kept

run_case "T32 a production src file with tests removed: still RED as before" 1 \
  "source inventory REMOVED file paths vs base — additions-only" \
  "keep_a" "keep_a" "$EMPTY" "$EMPTY" removed_src_file

echo "── teeth: $PASS passed, $FAILED failed ──"
[ "$FAILED" -eq 0 ]
