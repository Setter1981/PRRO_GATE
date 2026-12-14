#!/usr/bin/env bash
# CS-1R R1.2 — (re)mint the committed forward-inventory SHARDS at the CURRENT
# head. Human-run ONLY (like `cargo xtask update-purity-closure`); CI never
# auto-mints — a drift is meant to turn the gate RED so a human reviews and
# re-mints here. Regenerating is legitimate only when ADDING tests (the gate's
# additions-only control still bites on any removal at PR time).
#
# Writes docs/cs1r/inventory/manifests/<profile>/… and docs/cs1r/inventory/sources/…
# (layout: scripts/cs1r/inventory.py), deleting the shards of test binaries and
# source files that no longer exist and any legacy flat file. The supersession
# registry is hand-kept and never touched here.
#
# Usage: scripts/cs1r/mint_manifests.sh   (from any directory)
set -euo pipefail
ROOT="$(git -C "$(dirname "${BASH_SOURCE[0]}")" rev-parse --show-toplevel)"
cd "$ROOT"
CARGO="${CARGO:-cargo}"
TARGET="x86_64-unknown-linux-gnu"
TMP="$(mktemp -d)"
trap 'rm -rf "$TMP"' EXIT

# Each listing goes to a file FIRST: a failed `nextest list` stops here with the
# committed shards untouched.
echo "minting test-support manifest…"
( cd rust && "$CARGO" nextest list --workspace --features prro/test-support \
    --message-format json --locked --target "$TARGET" ) > "$TMP/test-support.json"
python3 scripts/cs1r/inventory.py mint-manifest test-support < "$TMP/test-support.json"

echo "minting live-dps manifest…"
( cd rust && "$CARGO" nextest list --workspace --features prro/test-support,prro/live-dps \
    --message-format json --locked --target "$TARGET" ) > "$TMP/live-dps.json"
python3 scripts/cs1r/inventory.py mint-manifest live-dps < "$TMP/live-dps.json"

echo "minting source inventory…"
python3 scripts/cs1r/inventory.py mint-sources
