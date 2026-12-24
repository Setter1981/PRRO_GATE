#!/usr/bin/env bash
# CS-1R R1.2 — forward additions-only inventory gate (three-way control).
#
# Enforces ALL THREE (spec §4 R1.2), profile in identity:
#   (1) live `nextest list` == committed manifest (no drift), per profile;
#   (2) the PR's manifest diff vs base may ONLY ADD identity rows — the sole
#       exception is an adjudicated retire-and-replace recorded EXACTLY in the
#       supersession registry (docs/cs1r/inventory/superseded_removals.tsv);
#   (3) every new source test file appears in the committed source inventory in
#       THIS PR (a new test can't be added-then-silently-deleted).
#
# The committed inventory is SHARDED (one file per test binary per profile, one per
# source test file — layout in scripts/cs1r/inventory.py), so two PRs touching
# different test files touch different inventory files. Every control runs on the
# WHOLE set: the shards concatenated (sorted) are byte-for-byte the former flat files.
#
# The TWO literal profile commands are frozen below (verbatim from spec §4 R1.2).
# `cargo-nextest` is pinned to 0.9.137 in CI (rust-prro.yml). `cargo` is pinned to
# 1.95.0 via rust-toolchain.toml.
#
# Usage:
#   scripts/cs1r/inventory_gate.sh            # controls (1) + (3) — always
#   scripts/cs1r/inventory_gate.sh --pr <base-ref>   # + control (2) additions-only
#
# Runs on the repository that contains this script (from any directory).
# Requires: cargo (+nextest), python3, git.
set -euo pipefail

ROOT="$(git -C "$(dirname "${BASH_SOURCE[0]}")" rev-parse --show-toplevel)"
cd "$ROOT"

# Exported: control (2) lists a DECLARED out-of-workspace package's tests with the same cargo
# (`cargo nextest list` in that folder, its own pinned toolchain) when a pending registry row
# names a replacement there (docs/cs1r/inventory/out_of_workspace_packages.txt). Only then — a
# PR without such a row builds nothing more than before.
export CARGO="${CARGO:-cargo}"
TARGET="x86_64-unknown-linux-gnu"
SCRIPTS="scripts/cs1r"
TMP="$(mktemp -d)"
trap 'rm -rf "$TMP"' EXIT

fail() { echo "❌ INVENTORY GATE: $*" >&2; exit 1; }
ok() { echo "✅ $*"; }

# ── the TWO literal profile commands (verbatim, spec §4 R1.2) ────────────────
list_test_support() {
  ( cd rust && "$CARGO" nextest list --workspace --features prro/test-support \
      --message-format json --locked --target "$TARGET" )
}
list_live_dps() {
  ( cd rust && "$CARGO" nextest list --workspace --features prro/test-support,prro/live-dps \
      --message-format json --locked --target "$TARGET" )
}

# ── control (1): live == committed, per profile ──────────────────────────────
# The shards of the profile, concatenated, must equal the live listing row for row
# (a drift prints the unified diff); and the shard files must be exactly the ones the
# mint writes (no stray / misplaced / hand-edited shard, no leftover legacy flat file).
check_profile() {
  local profile="$1"
  local lister="$2"
  "$lister" > "$TMP/$profile.json"
  python3 "$SCRIPTS/inventory.py" check-manifest "$profile" < "$TMP/$profile.json" \
    || fail "live \`nextest list\` != committed manifest ($profile). \
Re-mint: scripts/cs1r/mint_manifests.sh"
}

check_profile "test-support" list_test_support

# CI only (the workflow sets the variable on the REAL gate steps, never on the gate's teeth).
# The second profile links a second full set of test executables beside the first; together
# they ran a 145 GB runner out of disk (2026-12-17 #565, 2026-12-23 #632, 2026-12-24 #645:
# 109 GB free at the job's start, 51 MB at the second profile's link). Nothing after this
# point runs the first set, so its executables go before the second is built. Libraries stay;
# a crate whose features do not differ between the profiles is linked again, which is cheap.
# The two profile commands above are untouched.
if [ -n "${INVENTORY_GATE_FREE_FIRST_PROFILE:-}" ]; then
  df -h / | tail -1 >&2
  find "rust/target/$TARGET/debug/deps" -maxdepth 1 -type f -executable -size +20M -delete >&2 || true
  df -h / | tail -1 >&2
fi

check_profile "live-dps" list_live_dps

# ── control (3): source inventory drift + new-file-present ────────────────────
python3 "$SCRIPTS/inventory.py" check-sources \
  || fail "source inventory drift (control 3). Re-mint: scripts/cs1r/mint_manifests.sh"

# CS-1R4 — the CS-1R3 A1 "CI rust-change-detector consistency" block was DELETED
# here. It structurally checked the `changes` (detect rust changes) job + its
# canonical-prefix list, but CS-1R4 REMOVED that whole dispatch: the required
# `x86_64-unknown-linux-gnu` context now runs UNCONDITIONALLY (rust-prro.yml has
# no `changes` job / detector), so there is no detector left to keep consistent —
# the attackable surface (coverage gap / push-paths unsync / comment-injection)
# evaporated with the detector. `scripts/cs1r/manifest_detector_paths.py` and
# `scripts/cs1r/rust_change_paths.py` were deleted in the same change.

# ── control (2): additions-only vs base, with a recorded SUPERSESSION registry ──
# A removal (a test identity present in base but ABSENT in the PR) stays FORBIDDEN
# by default. The ONLY escape is an adjudicated retire-and-replace recorded EXACTLY
# in the supersession registry (docs/cs1r/inventory/superseded_removals.tsv):
#   (a) every removal MUST be registered (module,test) — no glob, no wildcard — by a
#       row NEW in this PR (a row inherited from the base recorded an earlier removal);
#   (b) every registry row must be PENDING (its removal is real vs base) or APPLIED
#       (its removal is already in the base: the test is absent from the PR — or, for
#       an inherited `#[ignore]`-flip row, the flip is already in the base). A row
#       naming a test that still EXISTS in the PR with no removal vs base is RED.
#       Applied rows are history: NOTHING has to be pruned after a merge;
#   (c) every PENDING row's REPLACEMENT test MUST exist in the current manifest
#       (retired coverage moved, it did not vanish) — or, written
#       `<package folder>@<binary-id>`, in the listing of a DECLARED out-of-workspace
#       package (docs/cs1r/inventory/out_of_workspace_packages.txt), listed here.
# Plus additions-only for the SOURCE inventory: a recorded source test file path may
# not vanish vs base — except a file under rust/<crate>/tests/ whose every test has a
# valid NEW row, or a helper that held no test, named by a NEW path row and included by
# no remaining test file. The base is read from its shards, or — for a base that predates
# the sharding — from its legacy flat files.
if [ "${1:-}" = "--pr" ]; then
  BASE_REF="${2:?--pr requires a base ref}"
  python3 "$SCRIPTS/inventory.py" check-pr "$BASE_REF" \
    || fail "control (2) vs $BASE_REF — additions-only / supersession registry / source additions-only (details above)"
fi

ok "CS-1R R1.2 inventory gate PASSED"
