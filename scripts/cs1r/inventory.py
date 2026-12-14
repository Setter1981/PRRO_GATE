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
          removal that (a) forces to be registered.
    Plus: no source test file path may vanish vs the base.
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
    registered = {(f[0], f[1]) for f, _raw in registry}
    registered_new = {(f[0], f[1]) for f, raw in registry if raw not in base_registry}

    removed_all: set[tuple[str, ...]] = set()
    pr_idents: set[tuple[str, ...]] = set()
    for profile in PROFILES:
        base_rows, how = rev_manifest_rows(base, profile)
        base_set, pr_set = set(base_rows), set(tree_manifest_rows(profile))
        removed = {ident(r) for r in base_set - pr_set}
        removed_all |= removed
        pr_idents |= {ident(r) for r in pr_set}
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
    still_exists, missing_replacement = [], []
    for f, raw in registry:
        key, repl = (f[0], f[1]), (f[2], f[3])
        if key in removed_all:
            counts["pending"] += 1
            if repl not in pr_idents:
                missing_replacement.append(f"supersession replacement '{repl[0]}::{repl[1]}' (retiring "
                                           f"'{key[0]}::{key[1]}') not found in the committed manifests")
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
    if not still_exists and not missing_replacement and not malformed:
        print("✅ supersession registry: " + ", ".join(f"{n} {k}" for k, n in counts.items())
              + "; every pending replacement exists")

    base_src, how = rev_source_lines(base)
    removed_src = sorted({source_path(ln) for ln in base_src} - {source_path(ln) for ln in tree_source_lines()})
    if removed_src:
        problems.append("----- source test files REMOVED from inventory -----\n" + "\n".join(removed_src)
                        + "\n→ source inventory REMOVED file paths vs base — additions-only")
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
