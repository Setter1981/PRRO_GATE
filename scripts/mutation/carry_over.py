#!/usr/bin/env python3
"""Which mutation legs of a pull request may be carried over from its previous round.

A round of the mutation gate is up to 100 legs. When it ends with ONE new survivor and the fix
is one added test, the next push used to test again every mutant the tests had already killed.
A leg that passed is carried over when nothing it depends on could have got weaker:

  - the round's KEY is the same: the same mutants, in the same legs, under the same rules, in a
    pull request merged into the same commit of the base branch (`round_key`);
  - since the previous round's head the branch changed only things that cannot weaken a test:
    docs, accepted survivors ADDED, lines ADDED under rust/<crate>/tests (`check_changes`).

FAIL-CLOSED: any doubt is a full round, with the reason named. This file does no network and no
git: `carry_over_ci.sh` fetches the inputs and hands them over as files, so every rule here is
tested in `carry_over_teeth.py` (run by run_teeth.sh in the always-running `gate-teeth` job).

  key      the round's key, from what `run.sh plan` wrote and the gate's own files
  decide   {"carry": [..], "run": [..], "reason": "..", "carried_all": bool, ..} on stdout
  publish  the plan job's outputs on stdout (and the step summary); a missing or inconsistent
           decision is a full round
  record   the round's record {"key", "head_sha", "legs", "passed"} on stdout
"""
import argparse
import hashlib
import json
import os
import re
import sys

SURVIVORS = "docs/mutation/baseline/survivors.txt"
TESTS = re.compile(r"rust/[^/]+/tests/.+")
# Text in an ADDED line of a test that can switch the test off or make it weaker: `/*` comments out
# what stands below it, `#![` is an attribute of the whole file. Plain text on purpose — a word that
# only looks like one of these costs a full round, nothing more.
WEAKENING = ("ignore", "cfg(", "should_panic", "return", "/*", "#![")
# `return` is the one word of the list that is also a word of the trade — a RETURN is a kind of
# receipt, so the tests of a return carry it in their names and their helpers' names, and a rule
# that knew no difference made every repeat round with such a test a full one. It weakens a test
# only as the KEYWORD: not as a part of a name (`a_return_escalated`, `ring_return(`), not as a
# quoted word (`"return"`), and not in a line that is a `//` comment from its first character on
# (a whole-line comment holds no code). Anything else — a `return` after code in the same line, in
# the middle of a string or behind a trailing comment — still costs a full round.
RETURN_KEYWORD = re.compile(r'(?<![\w"])return(?![\w"])')


def weakening_word(text):
    """The word of WEAKENING an added line of a test contains, or None."""
    for word in WEAKENING:
        if word == "return":
            if not text.lstrip().startswith("//") and RETURN_KEYWORD.search(text):
                return word
        elif word in text:
            return word
    return None
FORCE_TEXT = "[mutation-full]"
FORCE_LABEL = "mutation-full"
KEY = re.compile(r"[0-9a-f]{64}")
SHA = re.compile(r"[0-9a-f]{40}")
# The gate's own files outside scripts/mutation/ whose content is part of the key.
RULE_FILES = ("rust/.cargo/mutants.toml", ".github/workflows/mutation-diff.yml")


class Full(Exception):
    """A full round; the text is the reason shown in the step summary."""


# ── the key ──────────────────────────────────────────────────────────────────────


def round_key(diff, mutants, legs, per_shard, version, merged_into, root, log=None):
    """sha256 over everything that decides which mutants exist, which leg tests which, and by
    what rules. NOT in it: survivors.txt — accepting a survivor must not force a full round."""
    parts = [
        ("diff", diff),
        ("mutants", mutants),
        ("legs", str(legs).encode()),
        ("per-shard", str(per_shard).encode()),
        ("cargo-mutants", version),
        # CI tests the pull request MERGED into its base branch. When the base branch moves on,
        # the diff and the mutants can stay the same while the tests (or the code they run)
        # changed under them, and no diff of the branch itself shows it.
        ("merged-into", merged_into.encode()),
    ]
    files = []
    for folder, _, names in os.walk(os.path.join(root, "scripts/mutation")):
        files += [os.path.relpath(os.path.join(folder, n), root) for n in names]
    if not files:
        raise ValueError("no file under scripts/mutation")
    for path in sorted(files) + list(RULE_FILES):
        with open(os.path.join(root, path), "rb") as f:
            parts.append(("file " + path, f.read()))
    for name, data in parts:
        if name != "mutants" and not data.strip():
            raise ValueError(f"the key's part '{name}' is empty")
    whole = hashlib.sha256()
    for name, data in parts:
        digest = hashlib.sha256(data).hexdigest()
        whole.update(f"{name}\t{digest}\n".encode())
        if log:  # so that two rounds' logs show WHICH part made the keys differ
            print(f"key part: {digest[:16]}  {name}", file=log)
    return whole.hexdigest()


# ── the previous record ──────────────────────────────────────────────────────────


def is_int(x):
    return isinstance(x, int) and not isinstance(x, bool)


def leg_list(x, legs):
    """True when x is a list of distinct leg numbers of a round of `legs` legs."""
    return (
        isinstance(x, list)
        and all(is_int(n) and 0 <= n < legs for n in x)
        and len(set(x)) == len(x)
    )


def check_record(prev):
    if not isinstance(prev, dict):
        raise Full("the previous round's record is corrupt (not an object)")
    if not (isinstance(prev.get("key"), str) and KEY.fullmatch(prev["key"])):
        raise Full("the previous round's record is corrupt (key)")
    if not (isinstance(prev.get("head_sha"), str) and SHA.fullmatch(prev["head_sha"])):
        raise Full("the previous round's record is corrupt (head_sha)")
    if not (is_int(prev.get("legs")) and prev["legs"] > 0):
        raise Full("the previous round's record is corrupt (legs)")
    if not leg_list(prev.get("passed"), prev["legs"]):
        raise Full("the previous round's record is corrupt (passed: a leg out of range or named twice)")


# ── what changed since the previous round ────────────────────────────────────────


def added_lines(diff):
    """{path: [added lines]} of a `git diff -U0`. Counted by the hunk headers, so an added line
    that itself looks like a header is still an added line."""
    out, path, old, new = {}, None, 0, 0
    for line in diff.split("\n"):
        if old > 0 or new > 0:
            if line.startswith("+"):
                out.setdefault(path, []).append(line[1:])
                new -= 1
            elif line.startswith("-"):
                old -= 1
            elif line.startswith(" "):
                old, new = old - 1, new - 1
            elif not line.startswith("\\"):
                raise Full("the added lines of the changed tests could not be read")
        elif line.startswith("@@ "):
            m = re.match(r"@@ -\d+(?:,(\d+))? \+\d+(?:,(\d+))? @@", line)
            if not m:
                raise Full("the added lines of the changed tests could not be read")
            old, new = (1 if g is None else int(g) for g in m.groups())
        elif line.startswith("+++ "):
            path = line[4:].rstrip("\t")
            path = path[2:] if path.startswith("b/") else None
    return out


def check_changes(numstat, added_diff):
    """Every changed path must be one that cannot have weakened a test. `numstat` is made with
    --no-renames, so a rename arrives as a deletion plus an addition; a rename that arrives as
    one (`a => b`) is refused as such."""
    added = added_lines(added_diff)
    for line in numstat.split("\n"):
        if not line:
            continue
        m = re.fullmatch(r"(\d+|-)\t(\d+|-)\t(.+)", line)
        if not m:
            raise Full(f"the list of changed files could not be read: {line!r}")
        plus, minus, path = m.groups()
        if " => " in path:
            raise Full(f"a file was renamed: {path}")
        if plus == "-" or minus == "-":
            raise Full(f"a binary file changed: {path}")
        plus, minus = int(plus), int(minus)
        if path == SURVIVORS:
            if minus:
                raise Full(f"a line was deleted from {path}")
        elif path == "CLAUDE.md" or path.startswith("docs/"):
            pass
        elif TESTS.fullmatch(path):
            if minus:
                raise Full(f"a line was deleted from a test: {path}")
            if not plus:
                raise Full(f"a test file changed without an added line (its mode, or an empty file): {path}")
            if path.endswith(".rs"):
                lines = added.get(path, [])
                if len(lines) != plus:
                    raise Full(f"the added lines of {path} were not handed over whole ({len(lines)} of {plus})")
                for text in lines:
                    word = weakening_word(text)
                    if word:
                        raise Full(f"an added line of a test contains '{word}': {path}")
        else:
            raise Full(f"a file outside docs and tests changed: {path}")


# ── the decision ─────────────────────────────────────────────────────────────────


def decide(key, legs, prev, prev_run_head, ancestor, numstat, added_diff, label, message):
    """The legs to carry over; raises Full when none may be. `label` is True unless the caller
    knows the pull request does not carry the label."""
    if label:
        raise Full(f"asked for: the label `{FORCE_LABEL}`")
    if FORCE_TEXT in message:
        raise Full(f"asked for: `{FORCE_TEXT}` in the head commit's message")
    if not KEY.fullmatch(key):
        raise Full("this round has no key")
    check_record(prev)
    if prev["head_sha"] != prev_run_head:
        raise Full("the previous round's record names another head than its run")
    if prev["legs"] != legs:
        raise Full(f"the number of legs differs ({prev['legs']} then, {legs} now)")
    if prev["key"] != key:
        raise Full("the round's key differs (the mutants, the gate's rules, or the base branch's commit "
                   "the pull request is merged into)")
    if not ancestor:
        raise Full("the previous round's head is not an ancestor of this head")
    check_changes(numstat, added_diff)
    if not prev["passed"]:
        raise Full("no leg of the previous round passed")
    return sorted(prev["passed"])


def result(legs, carry, reason, run_id="", run_head=""):
    run = [n for n in range(legs) if n not in set(carry)]
    return {
        "carry": carry,
        "run": run,
        "reason": reason,
        "carried_all": not run,
        "from_run": run_id,
        "from_head": run_head,
    }


def read(path):
    with open(path, encoding="utf-8", errors="surrogateescape", newline="") as f:
        return f.read()


def cmd_key(a):
    def raw(path):
        with open(path, "rb") as f:
            return f.read()

    print(round_key(raw(a.diff), raw(a.mutants), a.legs, a.per_shard, raw(a.version),
                    a.merged_into, a.root, log=sys.stderr))


def cmd_decide(a):
    try:
        if a.none:
            raise Full(a.none)
        try:
            prev = json.loads(read(a.previous))
        except (OSError, ValueError):
            raise Full("the previous round's record is missing or is not JSON") from None
        carry = decide(a.key, a.legs, prev, a.previous_run_head, a.ancestor == "yes",
                       read(a.numstat), read(a.added), a.label != "false", read(a.message))
        reason = "only docs, accepted survivors and added test lines changed since that round"
    except Full as why:
        carry, reason = [], str(why)
    print(json.dumps(result(a.legs, carry, reason, a.previous_run, a.previous_run_head)))


# ── the plan job's outputs ───────────────────────────────────────────────────────


def checked_decision(text, legs):
    """The decision, or a full round when it is not exactly a partition of this round's legs."""
    try:
        d = json.loads(text)
        carry, run = d["carry"], d["run"]
        if leg_list(carry, legs) and leg_list(run, legs) and sorted(carry + run) == list(range(legs)):
            return result(legs, sorted(carry), str(d["reason"]), str(d["from_run"]), str(d["from_head"]))
    except (ValueError, KeyError, TypeError):
        pass
    return result(legs, [], "no usable decision from the carry-over step (it failed, or this is not a pull request)")


def outputs(d):
    return "".join(f"{k}={v}\n" for k, v in (
        ("matrix", json.dumps(d["run"])),
        ("run_any", "true" if d["run"] else "false"),
        ("carried_all", "true" if d["carried_all"] else "false"),
        ("carry", json.dumps(d["carry"])),
    ))


def summary(d, key):
    legs = len(d["carry"]) + len(d["run"])
    title = "full" if not d["carry"] else "all legs carried over" if d["carried_all"] else "carried over"
    before = f"run {d['from_run']}, head `{d['from_head']}`" if d["from_run"] else "none used"
    lines = [
        f"### Mutation round: {title}",
        "",
        f"- legs carried over: **{len(d['carry'])}** of {legs}; to run: **{len(d['run'])}**",
        f"- previous round: {before}",
        f"- reason: {d['reason']}",
        f"- round key: `{key or 'none'}`",
    ]
    if d["carry"]:
        lines.append(f"- legs to run: {', '.join(map(str, d['run'])) or 'none'}")
    return "\n".join(lines) + "\n"


def cmd_publish(a):
    try:
        text = read(a.decision)
    except OSError:
        text = ""
    d = checked_decision(text, a.legs)
    if a.summary:
        with open(a.summary, "a", encoding="utf-8", errors="backslashreplace") as f:
            f.write(summary(d, a.key))
    sys.stdout.write(outputs(d))


# ── the round's record ───────────────────────────────────────────────────────────


def record(key, head, legs, carry, jobs):
    """`jobs`: this run's jobs, `<name>\\t<conclusion>` a line. A leg passed when it was carried
    over into this round, or when every job of its name concluded `success`."""
    if not KEY.fullmatch(key) or not SHA.fullmatch(head) or legs < 1 or not leg_list(carry, legs):
        raise ValueError("the round's key, head, legs or carried legs are not usable")
    seen = {}
    for line in jobs.split("\n"):
        name, _, conclusion = line.partition("\t")
        m = re.fullmatch(r"mutation shard (\d+)", name)
        if m:
            seen.setdefault(int(m[1]), []).append(conclusion)
    if any(n >= legs for n in seen):
        raise ValueError("this run has a leg beyond the plan's number of legs")
    passed = {n for n, ends in seen.items() if all(e == "success" for e in ends)}
    return {"key": key, "head_sha": head, "legs": legs, "passed": sorted(passed | set(carry))}


def cmd_record(a):
    print(json.dumps(record(a.key, a.head, a.legs, json.loads(a.carry), read(a.jobs))))


def main():
    p = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    sub = p.add_subparsers(dest="cmd", required=True)

    c = sub.add_parser("key")
    for f in ("--diff", "--mutants", "--version", "--merged-into", "--root"):
        c.add_argument(f, required=True)
    c.add_argument("--legs", type=int, required=True)
    c.add_argument("--per-shard", type=int, required=True)
    c.set_defaults(go=cmd_key)

    c = sub.add_parser("decide")
    c.add_argument("--legs", type=int, required=True)
    c.add_argument("--none", help="there is nothing to compare with: the reason of the full round")
    c.add_argument("--key", default="")
    c.add_argument("--previous", default="", help="the previous round's record (JSON)")
    c.add_argument("--previous-run", default="")
    c.add_argument("--previous-run-head", default="", help="that run's head sha, as the API gives it")
    c.add_argument("--ancestor", default="no", help="yes: that head is an ancestor of this head")
    c.add_argument("--numstat", default="")
    c.add_argument("--added", default="", help="`git diff -U0` of rust/*/tests")
    c.add_argument("--label", default="", help="false: the pull request does not carry the label")
    c.add_argument("--message", default="", help="the head commit's message")
    c.set_defaults(go=cmd_decide)

    c = sub.add_parser("publish")
    c.add_argument("--legs", type=int, required=True)
    c.add_argument("--decision", required=True)
    c.add_argument("--key", default="")
    c.add_argument("--summary", default="")
    c.set_defaults(go=cmd_publish)

    c = sub.add_parser("record")
    for f in ("--key", "--head", "--carry", "--jobs"):
        c.add_argument(f, required=True)
    c.add_argument("--legs", type=int, required=True)
    c.set_defaults(go=cmd_record)

    a = p.parse_args()
    a.go(a)


if __name__ == "__main__":
    main()
