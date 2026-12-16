#!/usr/bin/env python3
"""CS-1R R1.2 — the SHARDED committed test inventory: layout, mint, read, and the checks.

WHY SHARDED. The inventory used to be three big generated files (`manifest.test-support.tsv`,
`manifest.live-dps.tsv`, `source_files.sha256`). Every PR that added or edited a test rewrote
lines of them, so two PRs touching DIFFERENT test files still conflicted there, and each merge
sent every other open PR back for a re-mint and a fresh CI run (the "inventory carousel").
Sharded, a PR touches only the shards of the test binaries and test source files it changes:

  docs/cs1r/inventory/manifests/<profile>/<binary-id, '::' written as '/'>.tsv
      one shard per (profile, nextest test binary) holding every identity row of that
      binary, sorted: `prro::held_send_auto_accept` ->
      manifests/test-support/prro/held_send_auto_accept.tsv; `prro_sidecar::bin/prro_sidecar`
      -> manifests/test-support/prro_sidecar/bin/prro_sidecar.tsv.
  docs/cs1r/inventory/manifests/<profile>/<package>/lib/<module file path>.tsv
      a crate's LIB unit tests, one shard per module FILE (see `row_shard_key`):
      `prro`'s `services::write_path::inline::tests::*` -> prro/lib/services/write_path/inline.tsv;
      tests at the crate root -> prro/lib/_root.tsv.
  docs/cs1r/inventory/sources/<repo-relative path>.sha256
      one shard per source test file: its single `<mark><TAB>path` line — the sha256 for a
      test file under rust/<crate>/tests/, `presence-only` for a production file under
      rust/<crate>/src/ (why: source_inventory.content_mark).
  docs/cs1r/inventory/superseded_removals.tsv
      the hand-kept supersession registry (not generated, not sharded).

The controls run on the WHOLE set: a profile's shards concatenated and sorted by the whole row
(Python string order) form the flat manifest, the source shards concatenated and sorted by path
the flat source inventory (`cat-manifest` / `cat-sources` print exactly that). On top, the shard
LAYOUT must be exactly what the mint writes — no stray, misplaced or hand-edited shard. NO
aggregate file (index, count, total hash) is committed: an aggregate is rewritten by every PR
and would bring the conflicts back.

Subcommands (run from the repo root; the gate and the mint call them):
  mint-manifest <profile>  < nextest-list.json   rewrite manifests/<profile>/ from a listing
  mint-sources                                    rewrite sources/ from the tree
  cat-manifest <profile> [<rev>]                  the concatenated manifest (tree, or a revision)
  cat-sources [<rev>]                             the concatenated source inventory
  check-manifest <profile> < nextest-list.json   control (1): live == committed (+ layout)
  check-sources                                   control (3): source inventory (+ layout)
  check-pr <base-rev>                             control (2): additions-only + supersession
A revision that predates the sharding is read from its legacy flat files, so a PR is gated
against a base on either side of the migration.
"""
from __future__ import annotations

import difflib
import json
import os
import re
import shutil
import subprocess
import sys

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import nextest_manifest  # noqa: E402
import source_inventory  # noqa: E402

INV = "docs/cs1r/inventory"
PROFILES = ("test-support", "live-dps")
SOURCES_DIR = f"{INV}/sources"
LEGACY_SOURCES = f"{INV}/source_files.sha256"
REGISTRY = f"{INV}/superseded_removals.tsv"
# A shard path segment: portable on every checkout (no ':' for Windows, no '.'/'..').
SEGMENT = re.compile(r"[A-Za-z0-9_][A-Za-z0-9_.+-]*")


def manifest_dir(profile: str) -> str:
    return f"{INV}/manifests/{profile}"


def legacy_manifest(profile: str) -> str:
    return f"{INV}/manifest.{profile}.tsv"


def say(msg: str) -> None:
    sys.stderr.write(msg + "\n")


# ── layout ────────────────────────────────────────────────────────────────────


def _rel(name: str, segments: list[str]) -> str:
    for seg in segments:
        if not SEGMENT.fullmatch(seg):
            raise SystemExit(
                f"inventory: cannot shard {name!r}: path segment {seg!r} is not [A-Za-z0-9_.+-]"
            )
    return "/".join(segments)


# A test-only module: where a test's module path stops naming its SOURCE FILE.
TEST_MODULE = re.compile(r"tests?|.+_tests?")


def row_shard_key(row: str) -> tuple[str, tuple[str, ...] | None]:
    """(binary-id, module) — the shard a row lives in. `module` is None for an integration
    test / bin binary (one shard per binary); for a crate's LIB unit tests (binary-id = the
    package name, no '::') it is the test's module path cut at its first test-only module,
    i.e. the module FILE the test sits in — so two PRs adding unit tests in different
    modules touch different shards: `services::write_path::inline::tests::x` -> module
    ('services', 'write_path', 'inline'); a test at the crate root -> ()."""
    fields = row.split("\t")
    binary = fields[2] if len(fields) > 2 else ""
    if "::" in binary or len(fields) < 4:
        return binary, None
    segs = fields[3].split("::")[:-1]
    for i, seg in enumerate(segs):
        if TEST_MODULE.fullmatch(seg):
            segs = segs[:i]
            break
    return binary, tuple(segs)


def manifest_shard(key: tuple[str, tuple[str, ...] | None]) -> str:
    binary, module = key
    segs = binary.replace("::", "/").split("/")
    if module is not None:
        segs += ["lib", *(module or ("_root",))]
    return _rel(binary, segs) + ".tsv"


def source_shard(path: str) -> str:
    return _rel(path, path.split("/")) + ".sha256"


def source_path(line: str) -> str:
    return line.split("\t", 1)[-1]


def _shard(lines, key_of, name_of, sort_key) -> dict[str, str]:
    """Group lines into {shard relpath: content}. Refuses two keys on one shard name, or two
    shard names that differ only by case (they would collide on a case-insensitive checkout)."""
    by_rel: dict[str, list[str]] = {}
    owner: dict[str, str] = {}
    for ln in lines:
        key = key_of(ln)
        rel = name_of(key)
        if owner.setdefault(rel, key) != key:
            raise SystemExit(f"inventory: {key!r} and {owner[rel]!r} map to one shard {rel!r}")
        by_rel.setdefault(rel, []).append(ln)
    folded: dict[str, str] = {}
    for rel in by_rel:
        if folded.setdefault(rel.casefold(), rel) != rel:
            raise SystemExit(f"inventory: shards {rel!r} and {folded[rel.casefold()]!r} differ only by case")
    return {
        rel: "".join(ln + "\n" for ln in sorted(lns, key=sort_key)) for rel, lns in by_rel.items()
    }


def manifest_files(rows: list[str]) -> dict[str, str]:
    return _shard(rows, row_shard_key, manifest_shard, lambda r: r)


def source_files(lines: list[str]) -> dict[str, str]:
    return _shard(lines, source_path, source_shard, source_path)


def concat_manifest(files: dict[str, str]) -> list[str]:
    return sorted(ln for content in files.values() for ln in content.splitlines())


def concat_sources(files: dict[str, str]) -> list[str]:
    return sorted((ln for content in files.values() for ln in content.splitlines()), key=source_path)


def live_source_lines() -> list[str]:
    return [f"{sha}\t{path}" for sha, path in source_inventory.collect(os.getcwd())]


# ── reading: working tree and git revisions ──────────────────────────────────


def read_dir(top: str) -> dict[str, str] | None:
    """Every file under `top` as {posix relpath: exact text}, or None if `top` is absent."""
    if not os.path.isdir(top):
        return None
    files = {}
    for dirpath, dirnames, filenames in os.walk(top):
        dirnames.sort()
        for fn in filenames:
            p = os.path.join(dirpath, fn)
            rel = os.path.relpath(p, top).replace(os.sep, "/")
            with open(p, "r", encoding="utf-8", newline="") as f:
                files[rel] = f.read()
    return files


def write_dir(top: str, files: dict[str, str]) -> None:
    """Replace `top` with exactly `files` — shards of removed binaries/files disappear."""
    if os.path.isdir(top):
        shutil.rmtree(top)
    for rel, content in sorted(files.items()):
        p = os.path.join(top, *rel.split("/"))
        os.makedirs(os.path.dirname(p), exist_ok=True)
        with open(p, "w", encoding="utf-8", newline="\n") as f:
            f.write(content)


def git(*args: str, stdin: bytes | None = None) -> subprocess.CompletedProcess:
    return subprocess.run(["git", *args], input=stdin, capture_output=True)


def verify_rev(rev: str) -> None:
    if git("rev-parse", "--verify", "--quiet", f"{rev}^{{commit}}").returncode != 0:
        raise SystemExit(f"inventory: base revision {rev!r} does not resolve to a commit")


def read_rev_file(rev: str, path: str) -> str | None:
    r = git("cat-file", "blob", f"{rev}:{path}")
    return r.stdout.decode("utf-8") if r.returncode == 0 else None


def read_rev_dir(rev: str, top: str) -> dict[str, str] | None:
    r = git("ls-tree", "-r", "-z", rev, "--", top + "/")
    if r.returncode != 0:
        raise SystemExit(f"inventory: git ls-tree {rev} {top}/ failed: {r.stderr.decode().strip()}")
    rels, oids = [], []
    for entry in filter(None, r.stdout.split(b"\0")):
        meta, path = entry.split(b"\t", 1)
        _mode, kind, oid = meta.split()
        if kind == b"blob":
            rels.append(path.decode("utf-8")[len(top) + 1 :])
            oids.append(oid.decode())
    if not rels:
        return None
    out = git("cat-file", "--batch", stdin="".join(o + "\n" for o in oids).encode()).stdout
    files, pos = {}, 0
    for rel in rels:
        nl = out.index(b"\n", pos)
        size = int(out[pos:nl].split()[2])
        files[rel] = out[nl + 1 : nl + 1 + size].decode("utf-8")
        pos = nl + 1 + size + 1
    return files


def rev_manifest_rows(rev: str, profile: str) -> tuple[list[str], str]:
    files = read_rev_dir(rev, manifest_dir(profile))
    if files is not None:
        return concat_manifest(files), f"{len(files)} shards"
    flat = read_rev_file(rev, legacy_manifest(profile))
    if flat is not None:
        return flat.splitlines(), "the legacy flat file"
    return [], "nothing (treated as empty)"


def rev_source_lines(rev: str) -> tuple[list[str], str]:
    files = read_rev_dir(rev, SOURCES_DIR)
    if files is not None:
        return concat_sources(files), f"{len(files)} shards"
    flat = read_rev_file(rev, LEGACY_SOURCES)
    if flat is not None:
        return flat.splitlines(), "the legacy flat file"
    return [], "nothing (treated as empty)"


def tree_manifest_rows(profile: str) -> list[str]:
    return concat_manifest(read_dir(manifest_dir(profile)) or {})


def tree_source_lines() -> list[str]:
    return concat_sources(read_dir(SOURCES_DIR) or {})


# ── mint ──────────────────────────────────────────────────────────────────────


def check_profile_name(profile: str) -> None:
    if profile not in PROFILES:
        raise SystemExit(f"inventory: unknown profile {profile!r} (expected one of {PROFILES})")


def drop_legacy(path: str) -> None:
    if os.path.exists(path):
        os.remove(path)
        print(f"removed the legacy flat file {path} (replaced by shards)")


def mint_manifest(profile: str) -> int:
    check_profile_name(profile)
    data = json.load(sys.stdin)  # parsed FIRST: a failed or truncated listing changes nothing
    rows = nextest_manifest.normalize(profile, data)
    files = manifest_files(rows)
    write_dir(manifest_dir(profile), files)
    drop_legacy(legacy_manifest(profile))
    print(f"minted {len(rows)} rows into {len(files)} shards under {manifest_dir(profile)}/")
    return 0


def mint_sources() -> int:
    lines = live_source_lines()
    files = source_files(lines)
    write_dir(SOURCES_DIR, files)
    drop_legacy(LEGACY_SOURCES)
    print(f"minted {len(lines)} source test files into {SOURCES_DIR}/")
    return 0


# ── control (1): live == committed, per profile ──────────────────────────────


def layout_problems(top: str, committed: dict[str, str], expected: dict[str, str]) -> list[str]:
    out = []
    for rel in sorted(set(committed) | set(expected)):
        if rel not in expected:
            out.append(f"{top}/{rel}: not a shard the mint writes (stray, misplaced or renamed)")
        elif rel not in committed:
            out.append(f"{top}/{rel}: missing (its rows sit in another file)")
        elif committed[rel] != expected[rel]:
            out.append(f"{top}/{rel}: differs from what the mint writes (rows of another shard, order or line endings)")
    return out


def check_manifest(profile: str) -> int:
    check_profile_name(profile)
    live = nextest_manifest.normalize(profile, json.load(sys.stdin))
    top = manifest_dir(profile)
    committed_files = read_dir(top) or {}  # no shards at all: every live row shows as drift
    if os.path.exists(legacy_manifest(profile)):
        say(f"the legacy flat file {legacy_manifest(profile)} is still present next to the shards — "
            "the mint deletes it; a stale copy would read as the inventory to a human")
        return 1
    committed = concat_manifest(committed_files)
    if committed != live:
        say(f"----- live vs committed drift ({profile}) -----")
        sys.stderr.writelines(
            difflib.unified_diff(
                [ln + "\n" for ln in committed],
                [ln + "\n" for ln in live],
                f"committed {top}/ (shards concatenated)",
                f"live nextest list ({profile})",
                n=0,
            )
        )
        return 1
    expected = manifest_files(live)
    problems = layout_problems(top, committed_files, expected)
    if problems:
        say(f"----- manifest shard layout != mint ({profile}) — the rows match, their files do not -----")
        say("\n".join(problems))
        return 1
    print(f"✅ profile '{profile}': live == committed ({len(live)} tests in {len(expected)} shards)")
    return 0


# ── control (3): source inventory ────────────────────────────────────────────


def check_sources() -> int:
    live = live_source_lines()
    committed_files = read_dir(SOURCES_DIR) or {}  # no shards: every live file reads as NEW
    failures = source_inventory.compare(concat_sources(committed_files), live)
    if os.path.exists(LEGACY_SOURCES):
        failures.append(f"the legacy flat file {LEGACY_SOURCES} is still present next to the shards — the mint deletes it")
    if not failures:
        failures = layout_problems(SOURCES_DIR, committed_files, source_files(live))
    if failures:
        say("SOURCE INVENTORY GATE FAILED:\n" + "\n".join(failures))
        return 1
    print(f"✅ source inventory: no drift, every source test file recorded ({len(live)} files)")
    return 0


# ── control (2): additions-only vs base, with the supersession registry ──────


def parse_registry(text: str) -> list[tuple[list[str], str]]:
    return [
        (raw.split("\t"), raw)
        for raw in text.splitlines()
        if raw.strip() and not raw.lstrip().startswith("#")
    ]


def ident(row: str) -> tuple[str, ...]:
    return tuple(row.split("\t")[2:4])  # (module = binary-id, test) — the registry's key


# ── moved out of the gateway workspace (2026-12-15) ──────────────────────────
#
# A test may move OUT of the `rust/` workspace into a DECLARED standalone package (the owner's
# ruling of 2026-12-15: another program's migration code is a separate tool, e.g.
# windows/webcheck-import). Such a replacement is written `<package folder>@<binary-id>` in the
# registry's repl_module column; the gate lists that package's tests itself
# (`cargo nextest list` in the folder) and never trusts the row. The packages allowed are the
# lines of OUT_OF_WORKSPACE — one explicit list, no pattern.
OUT_OF_WORKSPACE = f"{INV}/out_of_workspace_packages.txt"
# A registry row naming a removed SOURCE FILE instead of a test: removed_module is the file's
# repo path, removed_test / repl_module / repl_test are this mark.
NO_TEST = "-"


def declared_packages() -> set[str]:
    if not os.path.exists(OUT_OF_WORKSPACE):
        return set()
    with open(OUT_OF_WORKSPACE, encoding="utf-8") as f:
        return {ln.strip() for ln in f if ln.strip() and not ln.lstrip().startswith("#")}


def is_path_row(fields: list[str]) -> bool:
    return fields[0].startswith("rust/") and fields[0].endswith(".rs") and fields[1] == NO_TEST


def list_package(folder: str) -> tuple[set[tuple[str, ...]], str]:
    """The (binary-id, test) identities of a declared out-of-workspace package, listed by the
    same tool as the workspace (`cargo nextest list`, the package's own pinned toolchain), or
    the reason the listing failed."""
    cargo = os.environ.get("CARGO", "cargo")
    try:
        r = subprocess.run([cargo, "nextest", "list", "--message-format", "json", "--locked"],
                           cwd=folder, capture_output=True)
    except OSError as e:
        return set(), f"{cargo} could not be started: {e}"
    if r.returncode != 0:
        tail = r.stderr.decode("utf-8", "replace").strip().splitlines()[-5:]
        return set(), f"`cargo nextest list` failed in {folder} (exit {r.returncode}): " + " / ".join(tail)
    try:
        rows = nextest_manifest.normalize("listing", json.loads(r.stdout))
    except (ValueError, KeyError) as e:
        return set(), f"`cargo nextest list` in {folder} gave no readable listing: {e}"
    return {ident(row) for row in rows}, ""


def rev_package_name(rev: str, crate_dir: str) -> str:
    """The package name of `rust/<crate_dir>` at `rev` (its Cargo.toml), or the folder's name."""
    text = read_rev_file(rev, f"rust/{crate_dir}/Cargo.toml") or ""
    in_package = False
    for ln in text.splitlines():
        s = ln.strip()
        if s.startswith("["):
            in_package = s == "[package]"
        elif in_package:
            m = re.fullmatch(r'name\s*=\s*"([^"]+)"', s)
            if m:
                return m.group(1)
    return crate_dir


def test_target_of(path: str) -> tuple[str, str] | None:
    """(crate folder, test target) for an integration-test target file — `rust/<crate>/tests/
    <name>.rs` or `rust/<crate>/tests/<name>/main.rs` — else None (a helper module the test
    targets include, or not a test file at all)."""
    parts = path.split("/")
    if len(parts) == 4 and parts[0] == "rust" and parts[2] == "tests" and parts[3].endswith(".rs"):
        return parts[1], parts[3][: -len(".rs")]
    if len(parts) == 5 and parts[0] == "rust" and parts[2] == "tests" and parts[4] == "main.rs":
        return parts[1], parts[3]
    return None


def is_test_tree_file(path: str) -> bool:
    parts = path.split("/")
    return len(parts) >= 4 and parts[0] == "rust" and parts[2] == "tests" and path.endswith(".rs")


def references_to(path: str) -> list[str]:
    """The remaining test files of the same crate that still include the helper `path` — a
    `mod <name>;` of its module, or a `#[path = ...]` naming it."""
    parts = path.split("/")
    tests_dir = "/".join(parts[:3])
    rel = "/".join(parts[3:])
    name = parts[-2] if parts[-1] == "mod.rs" else parts[-1][: -len(".rs")]
    mod_decl = re.compile(rf"\bmod\s+{re.escape(name)}\s*;")
    out = []
    for dirpath, _dirs, files in os.walk(tests_dir):
        for fn in sorted(files):
            p = os.path.join(dirpath, fn).replace(os.sep, "/")
            if not fn.endswith(".rs") or p == path:
                continue
            with open(p, encoding="utf-8", errors="replace") as f:
                text = f.read()
            if mod_decl.search(text) or (rel in text and "#[path" in text):
                out.append(p)
    return sorted(out)


def check_pr(base: str) -> int:
    """Control (2), on the whole concatenated set of each profile.

    A REMOVAL is an identity row present in the base and absent in the PR (delete, rename,
    `#[ignore]` / un-`#[ignore]` — the row carries the flag, so a flag flip is a removal too).
      (a) every removal must be registered EXACTLY (module, test) by a row that is NEW in this
          PR — a row inherited verbatim from the base registry recorded an EARLIER removal and
          cannot cover a new one;
      (b) every registry row must be one of
            PENDING   — its test is removed vs the base in this PR;
            APPLIED   — its test is absent from the PR (so from the base too): the removal is
                        already in the base, the row is history and needs no pruning;
            APPLIED FLAG FLIP — inherited verbatim from the base registry, replacement == the
                        test itself (an `#[ignore]` flip registration) and the test is present:
                        the flip is already in the base;
          anything else names a test that still EXISTS in the PR with no removal vs the base
          (a bogus or obsolete registration) and is RED;
      (c) every PENDING row's replacement must exist in the PR's manifests. An APPLIED row's
          replacement was proven when that row was pending; retiring it later is itself a
          removal that (a) forces to be registered. A replacement written
          `<package folder>@<binary-id>` lives in a DECLARED out-of-workspace package
          (OUT_OF_WORKSPACE): the folder must be declared, and the gate lists that package's
          tests itself — the replacement must be in that listing.
    Plus: no source test file path may vanish vs the base — except a file under
    `rust/<crate>/tests/` whose every test (base rows of its test binary, both profiles) is
    registered by a NEW row with a valid replacement; a file that held no listed test (a helper
    module the targets include) only when a NEW path row names it and no remaining test file
    still includes it. A path row whose file still exists is RED; one whose file is absent
    from base and PR is applied history, as for test rows.
    """
    verify_rev(base)
    problems: list[str] = []

    registry = parse_registry(open(REGISTRY, encoding="utf-8").read() if os.path.exists(REGISTRY) else "")
    base_registry = {raw for _f, raw in parse_registry(read_rev_file(base, REGISTRY) or "")}
    malformed = [raw for f, raw in registry if len(f) < 4]
    if malformed:
        problems.append("----- malformed registry rows (need removed_module, removed_test, repl_module, repl_test[, reason]) -----\n"
                        + "\n".join(malformed))
    registry = [(f, raw) for f, raw in registry if len(f) >= 4]
    # Rows naming a removed source FILE (no test of their own) are judged with the sources below.
    path_rows = [(f, raw) for f, raw in registry if is_path_row(f)]
    registry = [(f, raw) for f, raw in registry if not is_path_row(f)]
    registered = {(f[0], f[1]) for f, _raw in registry}
    registered_new = {(f[0], f[1]) for f, raw in registry if raw not in base_registry}

    removed_all: set[tuple[str, ...]] = set()
    pr_idents: set[tuple[str, ...]] = set()
    base_idents: set[tuple[str, ...]] = set()
    for profile in PROFILES:
        base_rows, how = rev_manifest_rows(base, profile)
        base_set, pr_set = set(base_rows), set(tree_manifest_rows(profile))
        removed = {ident(r) for r in base_set - pr_set}
        removed_all |= removed
        pr_idents |= {ident(r) for r in pr_set}
        base_idents |= {ident(r) for r in base_set}
        unregistered = sorted(removed - registered)
        inherited_only = sorted((removed & registered) - registered_new)
        if unregistered:
            problems.append(f"----- REMOVED identities NOT in supersession registry ({profile}) -----\n"
                            + "\n".join("\t".join(k) for k in unregistered)
                            + f"\n→ manifest REMOVED test identities not recorded in {REGISTRY} ({profile}) — "
                            "additions-only unless an adjudicated retire-and-replace is registered "
                            "(delete/rename/#[ignore] is otherwise forbidden)")
        if inherited_only:
            problems.append(f"----- REMOVED identities registered only by a row INHERITED from the base registry ({profile}) -----\n"
                            + "\n".join("\t".join(k) for k in inherited_only)
                            + "\n→ that row recorded an EARLIER removal of the same test; this removal needs its own new row")
        if not unregistered and not inherited_only:
            print(f"✅ profile '{profile}': additions-only + registered-supersession vs {base} "
                  f"({len(pr_set - base_set)} added, {len(removed)} superseded; base read from {how})")

    counts = {"pending": 0, "applied": 0, "applied flag flip": 0}
    still_exists, missing_replacement, undeclared = [], [], []
    declared = declared_packages()
    listings: dict[str, tuple[set[tuple[str, ...]], str]] = {}
    invalid: set[tuple[str, ...]] = set()  # pending removals whose replacement is not valid
    for f, raw in registry:
        key, repl = (f[0], f[1]), (f[2], f[3])
        if key in removed_all:
            counts["pending"] += 1
            folder, at, binary = repl[0].partition("@")
            if not at:
                if repl not in pr_idents:
                    invalid.add(key)
                    missing_replacement.append(f"supersession replacement '{repl[0]}::{repl[1]}' (retiring "
                                               f"'{key[0]}::{key[1]}') not found in the committed manifests")
            elif folder not in declared:
                invalid.add(key)
                undeclared.append(f"'{folder}' (row retiring '{key[0]}::{key[1]}') is not a declared "
                                  f"out-of-workspace package — the declared ones are the lines of {OUT_OF_WORKSPACE}")
            else:
                if folder not in listings:
                    listings[folder] = list_package(folder)
                listed, failure = listings[folder]
                if failure or (binary, repl[1]) not in listed:
                    invalid.add(key)
                    missing_replacement.append(
                        f"supersession replacement '{binary}::{repl[1]}' (retiring '{key[0]}::{key[1]}') "
                        f"not found in the listing of the declared package {folder}"
                        + (f" — {failure}" if failure else ""))
        elif key not in pr_idents:
            counts["applied"] += 1
        elif raw in base_registry and repl == key:
            counts["applied flag flip"] += 1
        else:
            still_exists.append(raw)
    if still_exists:
        problems.append("----- registry rows naming a test that still EXISTS in the PR (no removal vs base) -----\n"
                        + "\n".join(still_exists)
                        + "\n→ a bogus or obsolete registration (it masks nothing but signals confusion) — delete the row")
    if missing_replacement:
        problems.append("----- pending supersessions whose replacement test does not exist -----\n"
                        + "\n".join(missing_replacement)
                        + "\n→ the replacement test must exist (retired coverage moved, it did not vanish)")
    if undeclared:
        problems.append("----- replacements in a package that is not declared out-of-workspace -----\n"
                        + "\n".join(undeclared)
                        + "\n→ a replacement outside the rust/ workspace may live only in a declared package")
    if not still_exists and not missing_replacement and not undeclared and not malformed:
        print("✅ supersession registry: " + ", ".join(f"{n} {k}" for k, n in counts.items())
              + "; every pending replacement exists"
              + (f" (out-of-workspace listed: {', '.join(sorted(listings))})" if listings else ""))

    base_src, how = rev_source_lines(base)
    base_paths = {source_path(ln) for ln in base_src}
    tree_paths = {source_path(ln) for ln in tree_source_lines()}
    removed_src = sorted(base_paths - tree_paths)
    registered_new_paths = {f[0] for f, raw in path_rows if raw not in base_registry}
    forbidden, unregistered_src, referenced, path_rows_existing, allowed = [], [], [], [], []
    for path in removed_src:
        target = test_target_of(path)
        held = []
        if target is not None:
            binary = f"{rev_package_name(base, target[0])}::{target[1]}"
            held = sorted(i for i in base_idents if i[0] == binary)
        if not is_test_tree_file(path):
            forbidden.append(path)
        elif held:
            # A test target: every test it held is a registered removal with a valid replacement.
            bad = [i for i in held if i not in registered_new or i in invalid or i not in removed_all]
            if bad:
                unregistered_src.append(f"{path}: " + ", ".join("::".join(i) for i in bad))
            else:
                allowed.append(f"{path} ({len(held)} tests registered)")
        elif path not in registered_new_paths:
            unregistered_src.append(f"{path}: held no listed test, and no NEW registry row names it "
                                    f"({path}\t{NO_TEST}\t{NO_TEST}\t{NO_TEST}\t<reason>)")
        else:
            users = references_to(path)
            if users:
                referenced.append(f"{path}: still included by " + ", ".join(users))
            else:
                allowed.append(f"{path} (helper, registered)")
    for f, raw in path_rows:
        if f[0] in tree_paths or os.path.exists(f[0]):
            path_rows_existing.append(raw)
    if forbidden:
        problems.append("----- source test files REMOVED from inventory -----\n" + "\n".join(forbidden)
                        + "\n→ source inventory REMOVED file paths vs base — additions-only")
    if unregistered_src:
        problems.append("----- source test files REMOVED while not every test they held has a valid NEW "
                        "registry row -----\n" + "\n".join(unregistered_src)
                        + "\n→ a test file under rust/<crate>/tests/ may vanish only when each of its tests is "
                        "a registered removal with a replacement that exists")
    if referenced:
        problems.append("----- helper source files REMOVED while a remaining test file still includes them -----\n"
                        + "\n".join(referenced))
    if path_rows_existing:
        problems.append("----- registry rows naming a source file that still EXISTS -----\n"
                        + "\n".join(path_rows_existing) + "\n→ delete the row")
    if not (forbidden or unregistered_src or referenced or path_rows_existing):
        if allowed:
            print(f"✅ source inventory: vs {base} (base read from {how}) only registered removals: "
                  + "; ".join(allowed))
        else:
            print(f"✅ source inventory: additions-only vs {base} (base read from {how})")

    if problems:
        say("\n".join(problems))
        return 1
    return 0


# ── cli ───────────────────────────────────────────────────────────────────────


def main(argv: list[str]) -> int:
    # Line-buffered: the ✅ lines (stdout) and the details (stderr) stay in order in a CI log.
    sys.stdout.reconfigure(line_buffering=True)
    cmd, args = (argv[0], argv[1:]) if argv else ("", [])
    if cmd == "mint-manifest" and len(args) == 1:
        return mint_manifest(args[0])
    if cmd == "mint-sources" and not args:
        return mint_sources()
    if cmd == "cat-manifest" and len(args) in (1, 2):
        check_profile_name(args[0])
        rows = rev_manifest_rows(args[1], args[0])[0] if len(args) == 2 else tree_manifest_rows(args[0])
        sys.stdout.write("".join(r + "\n" for r in rows))
        return 0
    if cmd == "cat-sources" and len(args) in (0, 1):
        lines = rev_source_lines(args[0])[0] if args else tree_source_lines()
        sys.stdout.write("".join(ln + "\n" for ln in lines))
        return 0
    if cmd == "check-manifest" and len(args) == 1:
        return check_manifest(args[0])
    if cmd == "check-sources" and not args:
        return check_sources()
    if cmd == "check-pr" and len(args) == 1:
        return check_pr(args[0])
    say("usage: inventory.py mint-manifest|mint-sources|cat-manifest|cat-sources|"
        "check-manifest|check-sources|check-pr … (see the module docstring)")
    return 2


if __name__ == "__main__":
    raise SystemExit(main(sys.argv[1:]))
