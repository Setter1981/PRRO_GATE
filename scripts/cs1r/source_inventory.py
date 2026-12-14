#!/usr/bin/env python3
"""CS-1R R1.2 / R1.4 — source-test-file inventory.

Emits a SORTED `<mark><TAB>repo-relative-path` manifest of every SOURCE test file
in scope (R1.4). `<mark>` is the file's sha256 for a test file under
`rust/<crate>/tests/`, and `presence-only` for a production file under
`rust/<crate>/src/` (why: `content_mark` below). Files in scope:
  * all `rust/**/tests/**/*.rs`
  * trybuild fixtures (`rust/**/tests/**/*.rs` under a `*compile_fail*` dir are
    already covered by the glob above; standalone `.rs` fixtures too)
  * all `rust/**/src/**/*.rs` carrying `#[test]`, `#[cfg(test)]`,
    `#[tokio::test]`, `#[rstest]`, `proptest!`, or a `#[path]` test module.

The gate uses this two ways: (1) a new test file must appear here in the same PR
(so a new test can't be added-then-silently-deleted), and (2) it is committed as a
stable diffable record. Run from the repo root.

The COMMITTED form is sharded — one file per source test file under
`docs/cs1r/inventory/sources/` (see `inventory.py`, which writes and checks it with
`collect()` and `compare()` below). This script's stdout is the concatenated (flat)
view; `--check` still compares the tree against such a flat file.

Usage:
    source_inventory.py            # print manifest to stdout
    source_inventory.py --check  <committed.tsv>   # exit 1 if live != committed
"""
import hashlib
import os
import re
import sys

TEST_MARKERS = re.compile(
    r"#\[test\]|#\[cfg\(test\)\]|#\[tokio::test\]|#\[rstest\]|"
    r"proptest!|#\[path\s*=|#\[cfg\(feature\s*=\s*\"live-dps\"\)\]"
)


def is_src_test_file(path: str) -> bool:
    try:
        with open(path, "r", encoding="utf-8", errors="replace") as f:
            return bool(TEST_MARKERS.search(f.read()))
    except OSError:
        return False


def collect(root: str) -> list[tuple[str, str]]:
    rust = os.path.join(root, "rust")
    rows = []
    for dirpath, dirnames, filenames in os.walk(rust):
        # Skip build output dirs. `target` AND `target-*`: a sibling build directory
        # inside the workspace is a real configuration — bd PRRO_GATE-9g5 gave
        # cargo-mutants its own `rust/target-mutants` so its MUTATED artifacts could
        # never land in the shared one. That directory contains generated `tests/`
        # trees (trybuild fixtures, build-script `out/*.rs`), and with only `target`
        # excluded the mint swept them into the manifest — CI then failed with
        # "committed source test file VANISHED" for paths that exist on no other
        # machine. Prefix match, so the next such directory is covered too.
        dirnames[:] = [
            d for d in dirnames if d != "target" and not d.startswith("target-")
        ]
        rel_dir = os.path.relpath(dirpath, root)
        parts = rel_dir.split(os.sep)
        in_tests = "tests" in parts
        in_src = "src" in parts
        for fn in filenames:
            if not fn.endswith(".rs"):
                continue
            abs_path = os.path.join(dirpath, fn)
            rel = os.path.relpath(abs_path, root).replace(os.sep, "/")
            take = False
            if in_tests:
                take = True  # every .rs under a tests/ tree (incl. trybuild fixtures)
            elif in_src and is_src_test_file(abs_path):
                take = True
            if take:
                rows.append((content_mark(abs_path, rel), rel))
    rows.sort(key=lambda r: r[1])
    return rows


# A production source file (`rust/<crate>/src/**`) is recorded by PRESENCE only. Hot
# production files are edited by many PRs at once; a content hash made every pair of
# them conflict on that file's inventory line even when git merged the code cleanly,
# and forced a re-mint after every merge. The hash enforced nothing the other
# controls miss: the tests a src file defines are pinned row by row by control (1)
# (live `nextest list` == committed manifests), and a changed hash was simply
# re-minted — control (2) checks recorded PATHS, never hashes. Presence keeps what
# does bite: a new src file with tests must be recorded, a recorded one may not
# vanish. Test files (`rust/<crate>/tests/**`) keep their content hash: two PRs
# editing the same test file is rare, and a real conflict.
PRESENCE_ONLY = "presence-only"


def content_mark(abs_path: str, rel: str) -> str:
    parts = rel.split("/")
    if len(parts) > 2 and parts[0] == "rust" and parts[2] == "tests":
        with open(abs_path, "rb") as f:
            return hashlib.sha256(f.read()).hexdigest()
    return PRESENCE_ONLY


def compare(committed: list[str], live: list[str]) -> list[str]:
    """R1.2 control (3) on `sha256<TAB>path` lines: every NEW source test file (live
    path not in committed paths) must be recorded in THIS PR; the SHA of each
    committed path must still match (drift check); no committed path may VANISH (a
    delete must be an explicit manifest edit, caught by the diff gate). The PATH SET
    being additions-only vs the base is the gate's control (2). Returns the failures."""
    failures = []
    committed_paths = {}
    for ln in committed:
        if "\t" not in ln:
            failures.append(f"malformed committed source inventory line (no TAB): {ln!r}")
            continue
        sha, path = ln.split("\t", 1)
        committed_paths[path] = sha
    live_paths = {ln.split("\t", 1)[1]: ln.split("\t", 1)[0] for ln in live}
    for path, sha in committed_paths.items():
        if path not in live_paths:
            failures.append(f"committed source test file VANISHED (not in tree): {path}")
        elif live_paths[path] != sha:
            failures.append(f"source test file CONTENT drifted (sha mismatch): {path}")
    for path in live_paths:
        if path not in committed_paths:
            failures.append(
                f"NEW source test file not in committed manifest — add it in this PR: {path}"
            )
    return failures


def main() -> int:
    root = os.getcwd()
    rows = collect(root)
    lines = [f"{sha}\t{path}" for sha, path in rows]
    if len(sys.argv) >= 2 and sys.argv[1] == "--check":
        committed_path = sys.argv[2]
        with open(committed_path) as f:
            committed = f.read().splitlines()
        live = lines
        failures = compare(committed, live)
        if failures:
            sys.stderr.write("SOURCE INVENTORY GATE FAILED:\n" + "\n".join(failures) + "\n")
            return 1
        sys.stderr.write(f"source inventory OK ({len(live)} files)\n")
        return 0
    for ln in lines:
        print(ln)
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
