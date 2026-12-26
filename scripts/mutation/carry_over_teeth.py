#!/usr/bin/env python3
"""TEETH for the mutation gate's carry-over (carry_over.py, carry_over_ci.sh, the workflow's
verdict). Run by run_teeth.sh in the always-running `gate-teeth` job; needs no cargo, no network
(`gh` is a stub) and no package beyond the standard library.

A carried-over leg is a leg that does NOT run, so every way to carry one over wrongly is a way
for the gate to pass without testing. Each refusal below is asserted by its REASON, not only by
its result: a case that is full for some other reason proves nothing about its own condition.

Run: python3 scripts/mutation/carry_over_teeth.py
"""
import json
import os
import shutil
import subprocess
import sys
import tempfile
import textwrap

HERE = os.path.dirname(os.path.abspath(__file__))
CO = os.path.join(HERE, "carry_over.py")
CI = os.path.join(HERE, "carry_over_ci.sh")
WORKFLOW = os.path.join(HERE, "../../.github/workflows/mutation-diff.yml")
TMP = tempfile.mkdtemp(prefix="carry-teeth-")
COUNT = {"passed": 0, "failed": 0}


def check(name, ok, detail=""):
    COUNT["passed" if ok else "failed"] += 1
    print(("✅ " if ok else "❌ ") + name)
    if not ok:
        print(textwrap.indent(str(detail), "    | "))


def sh(argv, cwd=None, env=None):
    p = subprocess.run(argv, cwd=cwd, env={**os.environ, **(env or {})}, text=True,
                       stdin=subprocess.DEVNULL, stdout=subprocess.PIPE, stderr=subprocess.PIPE)
    return p.returncode, p.stdout, p.stderr


def put(path, text):
    path = os.path.join(TMP, path)
    os.makedirs(os.path.dirname(path), exist_ok=True)
    with open(path, "w", encoding="utf-8", newline="") as f:
        f.write(text)
    return path


def get(path):
    with open(path, encoding="utf-8") as f:
        return f.read()


# ── decide ───────────────────────────────────────────────────────────────────────
KEY, OTHER_KEY = "a" * 64, "b" * 64
HEAD, OTHER_HEAD = "1" * 40, "2" * 40
TEST = "rust/prro/tests/t_a.rs"
RECORD = {"key": KEY, "head_sha": HEAD, "legs": 5, "passed": [0, 1, 3]}


def added(path, *lines):
    return (f"diff --git a/{path} b/{path}\nindex 1..2 100644\n--- a/{path}\n+++ b/{path}\n"
            f"@@ -10,0 +11,{len(lines)} @@ fn x()\n" + "".join(f"+{line}\n" for line in lines))


GOOD = added(TEST, "#[test]", "fn kills_it() { assert_eq!(a(), 1); }")


def decide(record=RECORD, numstat=f"2\t0\t{TEST}\n", diff=GOOD, message="Test: one more\n", **over):
    args = {"key": KEY, "legs": "5", "previous-run": "77", "previous-run-head": HEAD,
            "ancestor": "yes", "label": "false", **over}
    if record is not None:
        args["previous"] = put("d/record", record if isinstance(record, str) else json.dumps(record))
    args.update(numstat=put("d/numstat", numstat), added=put("d/added", diff),
                message=put("d/message", message))
    rc, out, err = sh([sys.executable, CO, "decide"] + [f"--{k}={v}" for k, v in args.items()])
    return json.loads(out) if rc == 0 else {"rc": rc, "err": err}


def full(name, reason, **kw):
    d = decide(**kw)
    ok = d.get("carry") == [] and d.get("run") == [0, 1, 2, 3, 4] and d.get("carried_all") is False
    check(f"{name} -> full", ok and reason in d["reason"], d)


def carried(name, carry, **kw):
    d = decide(**kw)
    want = [n for n in range(5) if n not in carry]
    check(f"{name} -> carried", d.get("carry") == carry and d.get("run") == want
          and d.get("carried_all") is (not want), d)


def rec(**over):
    return {**RECORD, **over}


def decide_teeth():
    full("C1 no previous record", "missing or is not JSON", record=None)
    full("C1b the previous record is not JSON", "missing or is not JSON", record="{")
    full("C2 the key differs", "key differs", record=rec(key=OTHER_KEY))
    full("C2b neither round has a key", "has no key", record=rec(key=""), key="")
    full("C3 the number of legs differs", "number of legs differs", record=rec(legs=6))
    full("C4 the previous head is not an ancestor", "not an ancestor", ancestor="no")
    full("C5 the record names another head than its run", "another head", record=rec(head_sha=OTHER_HEAD))
    for path in ("rust/prro/src/a.rs", "rust/prro/src/tests/a.rs", "rust/prro/migrations/060_x.sql",
                 "rust/Cargo.lock", "rust/prro/Cargo.toml", "scripts/mutation/run.sh",
                 ".github/workflows/mutation-diff.yml", "rust/.config/nextest.toml", "rust/tests/a.rs",
                 "tests/a.rs", "README.md", "x/docs/a.md", "x/rust/prro/tests/a.rs"):
        full(f"C6 {path} changed (one line added)", f"outside docs and tests changed: {path}",
             numstat=f"2\t0\t{TEST}\n1\t0\t{path}\n")
    full("C7 a test lost one line", "deleted from a test", numstat=f"2\t1\t{TEST}\n")
    full("C7b a fixture of the tests lost one line", "deleted from a test",
         numstat="0\t1\trust/prro/tests/fixtures/x.json\n")
    for word, line in (("ignore", "#[ignore]"), ("cfg(", "#[cfg(windows)]"),
                       ("should_panic", "#[should_panic]"), ("return", "    return;"),
                       ("/*", "/*"), ("#![", "#![allow(unused)]")):
        full(f"C8 an added {line.strip()} in a test", f"contains '{word}'",
             diff=added(TEST, "fn x() {", line))
    # `return` as the keyword, wherever it stands in the line.
    for line in ("    return Ok(());", "    if done { return }", "    return", "{return;}",
                 '    let url = "http://x"; return;', "    x(); // then\treturn; here",
                 "    return 1 // a note", "    (return);"):
        full(f"C8r an added {line.strip()!r} in a test", "contains 'return'",
             diff=added(TEST, "fn x() {", line))
    full("C8b ...also in an added line that looks like a diff header", "contains 'ignore'",
         diff=added(TEST, "++ b/x", "#[ignore]"))
    full("C8c ...also in the second changed test", "contains 'ignore'",
         numstat=f"2\t0\t{TEST}\n1\t0\trust/prro/tests/z.rs\n",
         diff=GOOD + added("rust/prro/tests/z.rs", "#[ignore]"))
    full("C9 the added lines of a test were not handed over", "not handed over whole", diff="")
    full("C9b ...or only a part of them", "not handed over whole", numstat=f"3\t0\t{TEST}\n")
    full("C9c ...or cut in the middle of a hunk's header", "could not be read", diff=GOOD + "@@ -1\n")
    full("C10 survivors.txt lost a line", "deleted from docs/mutation/baseline/survivors.txt",
         numstat="1\t1\tdocs/mutation/baseline/survivors.txt\n")
    full("C11 a renamed test (--no-renames: a deletion and an addition)", "deleted from a test",
         numstat="0\t9\trust/prro/tests/old.rs\n9\t0\trust/prro/tests/new.rs\n")
    full("C11b a renamed test (as a rename)", "was renamed", numstat="0\t0\trust/prro/tests/{a.rs => b.rs}\n")
    full("C11c a renamed doc (as a rename)", "was renamed", numstat="0\t0\tdocs/{a.md => b.md}\n")
    full("C12 a binary file of the tests changed", "binary file", numstat="-\t-\trust/prro/tests/x.cer\n")
    full("C12b a binary file of the docs changed", "binary file", numstat="-\t-\tdocs/x.gz\n")
    full("C13 a test changed its mode only", "without an added line", numstat=f"0\t0\t{TEST}\n")
    full("C14 the list of changed files is unreadable", "could not be read", numstat="garbage\n")
    full("C15 the label mutation-full", "the label", label="true")
    full("C15b it is not known whether the label is there", "the label", label="")
    full("C15c [mutation-full] in the head commit's message", "[mutation-full]", message="x\n\n[mutation-full]\n")
    for what, passed in (("a leg beyond the legs", [0, 5]), ("a leg named twice", [0, 1, 1]),
                         ("a negative leg", [-1]), ("a leg that is text", ["1"]),
                         ("a leg that is true", [True]), ("no list", 3)):
        full(f"C16 a corrupt record: {what}", "corrupt (passed", record=rec(passed=passed))
    full("C16b a corrupt record: no object", "corrupt", record=[1])
    full("C16c a corrupt record: the legs are text", "corrupt (legs)", record=rec(legs="5"))
    full("C17 nothing passed before", "no leg of the previous round passed", record=rec(passed=[]))
    full("C18 the caller found nothing to compare with", "gh is down", none="gh is down")

    # The negative teeth: a rule that refuses everything would pass all of the above.
    carried("C20 one test added", [0, 1, 3])
    carried("C20b the head did not change at all", [0, 1, 3], numstat="", diff="")
    carried("C21 every leg had passed", [0, 1, 2, 3, 4], record=rec(passed=[4, 3, 2, 1, 0]))
    carried("C22 docs rewritten, CLAUDE.md, a survivor accepted, a new fixture that says `return`", [0, 1, 3],
            numstat="1\t9\tdocs/a.md\n1\t9\tCLAUDE.md\n1\t0\tdocs/mutation/baseline/survivors.txt\n"
                    "4\t0\trust/prro/tests/fixtures/return.txt\n",
            diff=added("rust/prro/tests/fixtures/return.txt", "return", "ignore", "cfg(", "x"))
    carried("C23 a test FILE with `return` in its name (its header is not an added line)", [0, 1, 3],
            numstat="1\t0\trust/prro/tests/return_online.rs\n",
            diff=added("rust/prro/tests/return_online.rs", "fn x() {}"))
    # A RETURN is a kind of receipt: the word as a part of a name, as a quoted word, or in a line
    # that is a comment from its first character on, is not the keyword.
    for n, line in enumerate((
            "async fn the_drawer_stays_without_the_cash_of_a_return_escalated_after_it_was_stored() {",
            "    let doc = ring_return(&app, 5000).await;",
            '    assert_eq!(kind, "return");',
            "    // a return escalated after the drawer was stored",
            "/// The cash of a return the Z passed over.",
            "    let returned = cash_of(DocType::Return);")):
        carried(f"C24.{n} a test of a return: {line.strip()!r}", [0, 1, 3],
                diff=added(TEST, "#[test]", line))


# ── publish: the plan job's outputs ──────────────────────────────────────────────


def publish(decision, legs=5):
    path = os.path.join(TMP, "p/none")
    if decision is not None:
        path = put("p/decision", decision if isinstance(decision, str) else json.dumps(decision))
    summary = put("p/summary", "")
    rc, out, err = sh([sys.executable, CO, "publish", f"--legs={legs}", f"--decision={path}",
                       f"--summary={summary}", f"--key={KEY}"])
    return dict(line.split("=", 1) for line in out.splitlines()) if rc == 0 else {"err": err}, get(summary)


FULL_OUT = {"matrix": "[0, 1, 2, 3, 4]", "run_any": "true", "carried_all": "false", "carry": "[]"}


def publish_teeth():
    part = {"carry": [0, 1, 3], "run": [2, 4], "reason": "because", "carried_all": False,
            "from_run": "77", "from_head": HEAD}
    for name, d in (("no decision", None), ("a decision that is not JSON", "{"),
                    ("a leg neither carried nor run", {**part, "run": [2]}),
                    ("a leg both carried and run", {**part, "run": [2, 3, 4]}),
                    ("a decision for more legs", {**part, "run": [2, 4, 5]}),
                    ("nothing in it but carried_all", {"carried_all": True})):
        out, text = publish(d)
        check(f"P1 {name} -> a full round, and the summary says so",
              out == FULL_OUT and "round: full" in text and "no usable decision" in text, (out, text))
    out, text = publish(part)
    check("P2 legs carried over -> only the others in the matrix", out == {
        "matrix": "[2, 4]", "run_any": "true", "carried_all": "false", "carry": "[0, 1, 3]"}, out)
    check("P2 ...and the summary names the run, its head, the counts and the reason",
          all(s in text for s in ("round: carried over", "run 77", HEAD, "**3** of 5", "**2**", "because")), text)
    out, text = publish({**part, "carry": [0, 1, 2, 3, 4], "run": []})
    check("P3 every leg carried over -> run_any=false, carried_all=true", out == {
        "matrix": "[]", "run_any": "false", "carried_all": "true", "carry": "[0, 1, 2, 3, 4]"}, out)
    check("P3 ...and the summary says so", "all legs carried over" in text, text)
    out, _ = publish({**part, "carried_all": True})
    check("P4 carried_all is counted, not taken from the decision", out.get("carried_all") == "false", out)


# ── record ───────────────────────────────────────────────────────────────────────


def record(jobs, carry="[]", key=KEY, legs=5):
    rc, out, _ = sh([sys.executable, CO, "record", f"--key={key}", f"--head={HEAD}", f"--legs={legs}",
                     f"--carry={carry}", f"--jobs={put('r/jobs', jobs)}"])
    return json.loads(out) if rc == 0 else None


JOBS = ("mutation plan\tsuccess\nmutation shard 0\tsuccess\nmutation shard 1\tfailure\n"
        "mutation shard 2\tcancelled\nmutation shard 3\t\nx mutation shard 4\tsuccess\n"
        "mutation shard ${{ matrix.shard }}\tskipped\n")


def record_teeth():
    got = record(JOBS)
    check("R1 only a leg that concluded `success` passed",
          got == {"key": KEY, "head_sha": HEAD, "legs": 5, "passed": [0]}, got)
    got = record(JOBS, carry="[4, 2]")
    check("R2 ...and the legs carried over into the round", got and got["passed"] == [0, 2, 4], got)
    got = record("mutation shard 0\tsuccess\nmutation shard 0\tfailure\n")
    check("R3 a leg listed twice passed only if it passed both times", got and got["passed"] == [], got)
    check("R4 a leg beyond the plan's legs -> no record", record("mutation shard 5\tsuccess\n") is None)
    check("R5 no key -> no record", record(JOBS, key="") is None)
    check("R6 carried legs unknown (the plan did not finish) -> no record", record(JOBS, carry="") is None)


# ── the key ──────────────────────────────────────────────────────────────────────


def key_teeth():
    def key(**over):
        root = tempfile.mkdtemp(dir=TMP)
        files = {"scripts/mutation/run.sh": "run", "rust/.cargo/mutants.toml": "toml",
                 ".github/workflows/mutation-diff.yml": "yml",
                 "docs/mutation/baseline/survivors.txt": "s", **over.pop("files", {})}
        args = {"diff": "+x\n", "mutants": "m1\nm2\n", "version": "cargo-mutants 27.1.0\n", **over}
        for path, text in files.items():
            if text is not None:
                put(os.path.join(root, path), text)
        for name in ("diff", "mutants", "version"):
            args[name] = put(os.path.join(root, "in", name), args[name])
        args = {"legs": 5, "per-shard": 4, "merged-into": HEAD, "root": root, **args}
        rc, out, _ = sh([sys.executable, CO, "key"] + [f"--{k}={v}" for k, v in args.items()])
        return out.strip() if rc == 0 else None

    base = key()
    check("K1 the key is a sha256, and the same for the same round", base and len(base) == 64 and base == key(), base)
    for name, over in (
        ("the diff", {"diff": "+y\n"}),
        ("the ORDER of the mutants (it decides the legs)", {"mutants": "m2\nm1\n"}),
        ("the number of legs", {"legs": 6}),
        ("the mutants per leg", {"per-shard": 6}),
        ("the version of cargo-mutants", {"version": "cargo-mutants 27.2.0\n"}),
        ("the base branch's commit the pull request is merged into", {"merged-into": OTHER_HEAD}),
        ("a script of the gate", {"files": {"scripts/mutation/run.sh": "run2"}}),
        ("a new file beside the gate's scripts", {"files": {"scripts/mutation/sub/new.py": "x"}}),
        ("mutants.toml", {"files": {"rust/.cargo/mutants.toml": "toml2"}}),
        ("the workflow", {"files": {".github/workflows/mutation-diff.yml": "yml2"}}),
    ):
        got = key(**over)
        check(f"K2 another key when it changes: {name}", got and got != base, got)
    check("K3 the SAME key when a survivor is accepted",
          key(files={"docs/mutation/baseline/survivors.txt": "s\nt"}) == base)
    check("K4 no key without the workflow file", key(files={".github/workflows/mutation-diff.yml": None}) is None)
    check("K5 no key without the tool's version", key(version="") is None)


# ── the workflow's own shell, run as it stands there ─────────────────────────────


def run_block(step):
    """The `run: |` text of the workflow's step `- name: <step>`."""
    lines = get(WORKFLOW).split("\n")
    at = next(i for i, line in enumerate(lines) if line.strip() == f"- name: {step}")
    at = next(i for i in range(at, len(lines)) if lines[i].strip() == "run: |")
    indent = len(lines[at]) - len(lines[at].lstrip())
    body = []
    for line in lines[at + 1:]:
        if line.strip() and len(line) - len(line.lstrip()) <= indent:
            break
        body.append(line)
    return textwrap.dedent("\n".join(body))


def workflow_teeth():
    verdict = put("v/verdict.sh", run_block("verdict"))

    def v(name, passes, **env):
        env = {"CHANGES": "success", "INPATH": "true", "PLAN": "success", "SHARDS": "skipped",
               "CARRIED_ALL": "", **env}
        rc, out, err = sh(["bash", verdict], env=env)
        check(f"{name} -> {'passes' if passes else 'FAILS'}", rc == (0 if passes else 1), (rc, out, err))

    v("V1 the legs were skipped and carried_all is unset", False)
    v("V1b the legs were skipped and carried_all=false", False, CARRIED_ALL="false")
    v("V2 the legs were skipped because every one was carried over", True, CARRIED_ALL="true")
    v("V3 every leg of the round passed", True, SHARDS="success", CARRIED_ALL="false")
    for end in ("failure", "cancelled", ""):
        v(f"V4 the legs ended '{end}' while carried_all=true", False, SHARDS=end, CARRIED_ALL="true")
    for end in ("failure", "cancelled", "skipped"):
        v(f"V5 the plan ended '{end}' while carried_all=true", False, PLAN=end, CARRIED_ALL="true")
    v("V6 the scope detection failed while carried_all=true", False, CHANGES="failure", CARRIED_ALL="true")
    v("V7 nothing in-path changed", True, INPATH="false", PLAN="skipped")

    # The step that publishes the plan's outputs, with a carry_over.py that cannot run.
    step = put("v/round.sh", run_block("round"))
    for name, script, want in (("works", None, "matrix=[1]\nrun_any=true\ncarried_all=false\ncarry=[0]\n"),
                               ("is broken", "import sys\nprint('matrix=[]')\nsys.exit(1)\n",
                                "matrix=[0, 1]\nrun_any=true\ncarried_all=false\ncarry=[]\n")):
        root = tempfile.mkdtemp(dir=TMP)
        os.makedirs(os.path.join(root, "scripts/mutation"))
        target = os.path.join(root, "scripts/mutation/carry_over.py")
        shutil.copy(CO, target) if script is None else put(target, script)
        output = put(os.path.join(root, "output"), "")
        decision = put(os.path.join(root, "decision"), json.dumps(
            {"carry": [0], "run": [1], "reason": "x", "from_run": "7", "from_head": HEAD}))
        rc, _, err = sh(["bash", step], cwd=root, env={
            "LEGS": "2", "ALL_LEGS": "[0, 1]", "KEY": "", "DECISION": decision, "GITHUB_OUTPUT": output,
            "GITHUB_STEP_SUMMARY": os.path.join(root, "summary")})
        check(f"V8 the plan's outputs when carry_over.py {name}", rc == 0 and get(output) == want, (rc, get(output), err))

    text = get(WORKFLOW)
    for name, line in (
        ("the legs run unless every one was carried over",
         "if: needs.changes.outputs.inpath == 'true' && needs.plan.outputs.run_any == 'true'"),
        ("the matrix is the plan's list of legs to run", "shard: ${{ fromJSON(needs.plan.outputs.matrix) }}"),
        ("a leg keeps its number: <leg>/<all legs>",
         "MUTATION_SHARD: ${{ matrix.shard }}/${{ needs.plan.outputs.shards }}"),
        ("the verdict reads carried_all from the plan", "CARRIED_ALL: ${{ needs.plan.outputs.carried_all }}"),
        ("the verdict job always runs", "if: always()"),
    ):
        check(f"V9 wiring: {name}", line in [x.strip() for x in text.split("\n")])
    after = text.split("- name: verdict")[1].split("\n      - ")[1:]
    check("V10 no step after the verdict can change it (3 steps, each continue-on-error)",
          len(after) == 3 and all("\n        continue-on-error: true\n" in s for s in after), after)


# ── carry_over_ci.sh: a real git history, a stub gh ──────────────────────────────

GH = r"""#!/usr/bin/env bash
# What the real `gh ... --jq` prints, from files in $GH_DIR. A missing file = the call fails.
case "$1 $2" in
  "run list")     exec cat "$GH_DIR/runs" ;;
  "run download") for a in "$@"; do [ "${prev:-}" = -D ] && dir="$a"; prev="$a"; done
                  mkdir -p "$dir" && exec cp "$GH_DIR/record-$3" "$dir/mutation-round.json" ;;
  "api "*/jobs*)  exec cat "$GH_DIR/jobs" ;;
  "api "*/artifacts*) id="${2#*/runs/}"; exec cat "$GH_DIR/artifacts-${id%%/*}" ;;
esac
exit 9
"""


class Fixture:
    """main goes on after the branch was made; round 1 tests the branch's head h1 merged into it."""

    def __init__(self):
        self.root = tempfile.mkdtemp(dir=TMP)
        self.gh = tempfile.mkdtemp(dir=TMP)
        self.bin = tempfile.mkdtemp(dir=TMP)
        put(os.path.join(self.bin, "gh"), GH)
        os.chmod(os.path.join(self.bin, "gh"), 0o755)
        self.git("init", "-q", "-b", "main")
        for p, t in (("rust/prro/src/a.rs", "fn a() {}\n"), ("rust/prro/src/b.rs", "fn b() {}\n"),
                     (TEST, "#[test]\nfn t() {\n}\n"), ("rust/.cargo/mutants.toml", "x\n"),
                     (".github/workflows/mutation-diff.yml", "x\n"), ("scripts/mutation/run.sh", "x\n")):
            self.write(p, t)
        self.commit("base")
        self.git("switch", "-q", "-c", "pr")
        self.write("rust/prro/src/a.rs", "fn a() { 1; }\n")
        self.h1 = self.commit("the change")
        self.advance_main("rust/prro/src/b.rs", "fn b() { 2; }\n")
        self.checkout_merge(self.h1)

    def git(self, *args):
        env = {"GIT_CONFIG_GLOBAL": "/dev/null", "GIT_CONFIG_SYSTEM": "/dev/null",
               **{f"GIT_{r}_{k}": "t@t" for r in ("AUTHOR", "COMMITTER") for k in ("NAME", "EMAIL")}}
        rc, out, err = sh(["git", *args], cwd=self.root, env=env)
        if rc:
            raise RuntimeError(f"git {args}: {err}")
        return out.strip()

    def write(self, path, text):
        put(os.path.join(self.root, path), text)

    def commit(self, message):
        self.git("add", "-A")
        self.git("commit", "-q", "--allow-empty", "-m", message)
        return self.git("rev-parse", "HEAD")

    def advance_main(self, path, text):
        self.git("switch", "-q", "main")
        self.write(path, text)
        self.commit("main goes on")

    def push(self, message, **files):
        """Another commit on the pull request; HEAD becomes its merge, as CI checks it out."""
        self.git("switch", "-q", "pr")
        for path, text in files.items():
            self.write(path, text)
        head = self.commit(message)
        self.checkout_merge(head)
        return head

    def checkout_merge(self, head):
        self.git("switch", "-q", "--detach", "main")
        self.git("merge", "-q", "--no-ff", "-m", "merge", head)

    def serve(self, name, text):
        put(os.path.join(self.gh, name), text)

    def ci(self, mode, head, **over):
        rounds = tempfile.mkdtemp(dir=TMP)
        plan = tempfile.mkdtemp(dir=TMP)
        for name, text in (("diff", "+x\n"), ("mutants", "m\n"), ("version", "v\n")):
            put(os.path.join(plan, name), text)
        output = put(os.path.join(rounds, "output"), "")
        env = {"PATH": self.bin + ":" + os.environ["PATH"], "GH_DIR": self.gh, "ROUND_DIR": rounds,
               "MUTATION_PLAN_DIR": plan, "LEGS": "3", "PER_SHARD": "4", "HEAD_REF": "pr",
               "PR_HEAD_SHA": head, "FULL_LABEL": "false", "GITHUB_OUTPUT": output,
               "GITHUB_REPOSITORY": "o/r", "GITHUB_RUN_ID": "300", **over}
        rc, out, err = sh(["bash", CI, mode], cwd=self.root, env=env)

        def load(name):
            path = os.path.join(rounds, name)
            return json.loads(get(path)) if os.path.exists(path) else {}
        return {"rc": rc, "decision": load("decision.json"), "record": load("mutation-round.json"),
                "key": get(output).strip().removeprefix("key="), "log": out + err}


def ci_teeth():
    f = Fixture()
    f.serve("runs", "")
    first = f.ci("plan", f.h1)
    check("E1 the first round: full, and it has a key",
          first["rc"] == 0 and first["decision"].get("run") == [0, 1, 2] and len(first["key"]) == 64
          and "no earlier completed run" in first["decision"]["reason"], first)
    f.serve("jobs", "mutation shard 0\tsuccess\nmutation shard 1\tfailure\nmutation shard 2\tsuccess\n")
    r1 = f.ci("record", f.h1, KEY=first["key"], CARRY="[]")
    check("E2 its record: the head, the key, the legs that passed",
          r1["record"] == {"key": first["key"], "head_sha": f.h1, "legs": 3, "passed": [0, 2]}, r1)

    f.serve("runs", f"300 {f.h1}\n202 {f.h1}\n201 {f.h1}\n")
    f.serve("artifacts-202", "0\n")
    f.serve("artifacts-201", "1\n")
    f.serve("record-201", json.dumps(r1["record"]))
    good = {TEST: "#[test]\nfn t() {\n}\n#[test]\nfn kills() {\n}\n", "docs/чек.md": "text\n"}
    h2 = f.push("a test", **good)
    second = f.ci("plan", h2)
    check("E3 a test added: the legs that passed are carried over, from the newest run WITH a record, "
          "though main was ahead of the branch all along",
          second["decision"].get("carry") == [0, 2] and second["decision"]["run"] == [1]
          and second["decision"]["from_run"] == "201", second)
    f.serve("jobs", "mutation shard 1\tsuccess\n")
    r2 = f.ci("record", h2, KEY=second["key"], CARRY="[0, 2]")
    check("E4 the record of a carried round is complete", r2["record"].get("passed") == [0, 1, 2], r2)

    def is_full(name, reason, got):
        check(f"{name} -> full", got["rc"] == 0 and got["decision"].get("carry") == []
              and got["decision"]["run"] == [0, 1, 2] and reason in got["decision"]["reason"], got)

    is_full("E5 the label", "the label", f.ci("plan", h2, FULL_LABEL="true"))
    is_full("E6 the checkout merges another head", "not the pull request's head", f.ci("plan", f.h1))
    is_full("E7 run.sh plan left nothing", "run.sh plan left no 'diff'",
            f.ci("plan", h2, MUTATION_PLAN_DIR=os.path.join(TMP, "none")))
    f.git("switch", "-q", "pr")
    got = f.ci("plan", h2)
    is_full("E8 the checkout is not a merge", "not a merge", got)
    check("E8 ...and the round has no key (so it leaves no record)", got["key"] == "", got)
    f.checkout_merge(h2)
    for name, file, reason in (("E9 gh run list fails", "runs", "could not be listed (gh run list)"),
                               ("E9b the list of artifacts fails", "artifacts-201", "artifacts of run 201"),
                               ("E9c the download fails", "record-201", "could not be downloaded")):
        kept = get(os.path.join(f.gh, file))
        os.remove(os.path.join(f.gh, file))
        is_full(name, reason, f.ci("plan", h2))
        f.serve(file, kept)
    f.serve("record-201", "")
    is_full("E9d the record is empty", "not JSON", f.ci("plan", h2))
    f.serve("record-201", json.dumps(r1["record"]))
    os.remove(os.path.join(f.gh, "jobs"))
    got = f.ci("record", h2, KEY=second["key"], CARRY="[0, 2]")
    check("E10 the jobs cannot be listed -> no record", got["rc"] != 0 and got["record"] == {}, got)

    is_full("E11 the head commit says [mutation-full]", "[mutation-full]",
            f.ci("plan", f.push("again\n\n[mutation-full]")))
    is_full("E12 the source changed too", "changed: rust/prro/src/a.rs",
            f.ci("plan", f.push("src", **{"rust/prro/src/a.rs": "fn a() { 1; }\n\n"})))
    f.git("switch", "-q", "-C", "pr", h2)
    f.git("mv", TEST, "rust/prro/tests/t_b.rs")
    is_full("E13 the test was renamed", "deleted from a test", f.ci("plan", f.push("rename")))
    f.git("switch", "-q", "-C", "pr", h2)
    f.advance_main("rust/prro/src/b.rs", "fn b() { 3; }\n")
    f.checkout_merge(h2)
    is_full("E14 only main went on: the diff and the mutants are the same, the merged tree is not",
            "key differs", f.ci("plan", h2))
    f.git("switch", "-q", "main")
    f.git("reset", "-q", "--hard", "HEAD~1")
    f.git("switch", "-q", "-C", "pr", f.h1)
    f.git("commit", "-q", "--amend", "-m", "rewritten")
    f.serve("runs", f"201 {f.h1}\n")
    is_full("E15 the branch was rewritten", "not an ancestor", f.ci("plan", f.push("more", **good)))
    f.serve("runs", f"201 {'0' * 40}\n")
    f.serve("record-201", json.dumps({**r1["record"], "head_sha": "0" * 40}))
    is_full("E15b ...and the old head is not even in the checkout", "not an ancestor",
            f.ci("plan", f.git("rev-parse", "HEAD^2")))


def main():
    try:
        for teeth in (decide_teeth, publish_teeth, record_teeth, key_teeth, workflow_teeth, ci_teeth):
            try:
                teeth()
            except Exception as e:  # noqa: BLE001 — a crash is a failed tooth, never a skipped one
                check(f"{teeth.__name__} ran to its end", False, repr(e))
    finally:
        shutil.rmtree(TMP, ignore_errors=True)
    print(f"── carry-over teeth: {COUNT['passed']} passed, {COUNT['failed']} failed ──")
    sys.exit(1 if COUNT["failed"] or not COUNT["passed"] else 0)


if __name__ == "__main__":
    main()
