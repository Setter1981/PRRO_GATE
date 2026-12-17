#!/usr/bin/env python3
"""Measure the teeth of the spec #6 port skeleton. Nothing here is a claim: it is a count.

    python3 docs/superpowers/specs/2026-08-27-spec6-port-skeleton.measure.py

Four passes over scratch copies (the committed skeleton is never edited):

  matrix-delete   every `Some(C::X)` cell of `matrix()` -> `None`
  matrix-swap     every cell -> a different continuation
  disposition     every result of `store_err_disposition()` -> a different one
  executor        hand-written mutations of the lanes, `resolve()`, the coherence gate
  probes          snippets that must FAIL to compile (sealed values, lease), plus positive
                  controls that must compile

A mutant is KILLED when it compiles and at least one test fails, a SURVIVOR when it compiles
and every test passes, and UNVIABLE when it does not compile (reported, never counted as a
kill). Exit status is non-zero if there is any survivor or any probe with the wrong result.

Needs only `rustc` (pinned 1.95.0); looks in PATH, then ~/.cargo/bin.
"""
import concurrent.futures
import os
import re
import shutil
import subprocess
import sys
import tempfile

HERE = os.path.dirname(os.path.abspath(__file__))
SKELETON = os.path.join(HERE, "2026-08-27-spec6-port-skeleton.rs")
RUSTC = shutil.which("rustc") or os.path.expanduser("~/.cargo/bin/rustc")
SRC = open(SKELETON, encoding="utf-8").read()

CONTINUATIONS = [
    "Advance", "TerminalSuccess", "TerminalRefusal", "ThenRefusalTerminalise",
    "AnswerInProgress", "StructuralDrift", "SwallowedRetryRead", "ResolveAgainstLedger",
    "ResolveReplay",
]
DISPOSITIONS = [
    "SwallowAndContinue", "ThenPreAcquireTerminalise", "ThenRefusalTerminalise",
    "ThenResolveReplay", "Propagate",
]
FAKE_STEP = ("Ok(CommandStep { outcome: ApplyOutcome::Applied(AppliedFacts "
             "{ server_fiscal_no: None }), continuation: Continuation::TerminalRefusal })")


def span(start_marker, end_marker):
    a = SRC.index(start_marker)
    return a, SRC.index(end_marker, a)


def build(workdir, name, source, test=True):
    """Compile `source`; return (compiled, stderr, binary_path)."""
    path = os.path.join(workdir, name + ".rs")
    binary = os.path.join(workdir, name)
    with open(path, "w", encoding="utf-8") as f:
        f.write(source)
    cmd = [RUSTC, "--edition", "2021", "-A", "warnings", path, "-o", binary]
    cmd += ["--test"] if test else ["--crate-type", "lib"]
    p = subprocess.run(cmd, capture_output=True, text=True)
    return p.returncode == 0, p.stderr, binary


# The double-entry tests compare `matrix()` / `store_err_disposition()` with a second copy of the
# table. They kill every table mutant BY CONSTRUCTION, so a second run skips them to count how
# many mutants the LANES notice through behaviour alone.
DOUBLE_ENTRY = ["matrix_is_exactly_the_spec_table", "every_closed_variant_is_used_by_the_matrix",
                "store_err_disposition_is_exactly_the_spec_table", "the_same_plan_differs_by_phase"]


def run_mutant(args):
    workdir, name, source = args
    ok, _stderr, binary = build(workdir, name, source)
    if not ok:
        return name, "UNVIABLE", False
    p = subprocess.run([binary], capture_output=True, text=True)
    skips = [a for t in DOUBLE_ENTRY for a in ("--skip", t)]
    q = subprocess.run([binary, *skips], capture_output=True, text=True)
    return name, "SURVIVOR" if p.returncode == 0 else "KILLED", q.returncode != 0


def matrix_mutants():
    a, b = span("pub fn matrix(", "\n/// tx E's CAS key.")
    cells = [m for m in re.finditer(r"Some\(C::(\w+)\)", SRC[a:b])]
    delete, swap = [], []
    for i, m in enumerate(cells):
        s, e = a + m.start(), a + m.end()
        cur = m.group(1)
        other = "Advance" if cur != "Advance" else "TerminalRefusal"
        assert cur in CONTINUATIONS, cur
        line = SRC.count("\n", 0, s) + 1
        delete.append((f"D{i:02d}_L{line}_{cur}", SRC[:s] + "None" + SRC[e:]))
        swap.append((f"W{i:02d}_L{line}_{cur}_to_{other}", SRC[:s] + f"Some(C::{other})" + SRC[e:]))
    return delete, swap


def disposition_mutants():
    a, b = span("pub fn store_err_disposition(", "\n/// §5.1.3, executable.")
    a = SRC.index("match plan {", a)
    out = []
    offset = a
    for line in SRC[a:b].splitlines(keepends=True):
        if not line.lstrip().startswith("//"):
            for m in re.finditer(r"\b(" + "|".join(DISPOSITIONS) + r")\b", line):
                cur = m.group(1)
                other = DISPOSITIONS[(DISPOSITIONS.index(cur) + 1) % len(DISPOSITIONS)]
                s, e = offset + m.start(), offset + m.end()
                ln = SRC.count("\n", 0, s) + 1
                out.append((f"P{len(out):02d}_L{ln}_{cur}_to_{other}", SRC[:s] + other + SRC[e:]))
        offset += len(line)
    return out


# (name, old, new, which occurrence — 0-based, what it breaks)
EXECUTOR = [
    ("E01_pre_marker_refusal_not_terminalised",
     "Continuation::ThenRefusalTerminalise => {\n"
     "                        self.terminalise(send_error_terminalise(request)).await\n"
     "                    }\n"
     "                    // Not a refusal",
     "Continuation::ThenRefusalTerminalise => {\n"
     "                        Ok(CommandStep { outcome: out, continuation: Continuation::TerminalRefusal })\n"
     "                    }\n"
     "                    // Not a refusal", 0),
    ("E02_replay_kind_terminalised_B1_regression",
     "Continuation::ResolveReplay => {\n"
     "                        Ok(CommandStep { outcome: out, continuation: Continuation::ResolveReplay })\n"
     "                    }",
     "Continuation::ResolveReplay => {\n"
     "                        self.terminalise(send_error_terminalise(request)).await\n"
     "                    }", 0),
    ("E03_wire_refusal_not_terminalised",
     "Err(ev) => self.consume_post_marker_refusal(ev).await,",
     "Err(_ev) => " + FAKE_STEP + ",", 0),
    ("E04_incoherent_receipt_not_terminalised",
     "return self.consume_post_marker_refusal(ev).await;",
     "let _ = ev; return " + FAKE_STEP + ";", 0),
    ("E05_send_lane_lease_check_removed", "if lease.fiscal_number() != fn_id {", "if false {", 0),
    ("E06_abort_lane_lease_check_removed", "if lease.fiscal_number() != fn_id {", "if false {", 1),
    ("E07_p8_conflict_not_terminalised",
     "Stepped::Resolved(_, Continuation::ThenRefusalTerminalise) => {\n"
     "                        self.terminalise(send_error_terminalise(request)).await\n"
     "                    }",
     "Stepped::Resolved(outcome, Continuation::ThenRefusalTerminalise) => {\n"
     "                        Ok(CommandStep { outcome, continuation: Continuation::TerminalRefusal })\n"
     "                    }", 0),
    ("E08_p8_ignores_the_matrix_value",
     "Stepped::Resolved(outcome, Continuation::Advance) => {",
     "Stepped::Resolved(outcome, _) => {", 0),
    ("E09_resolve_accepts_a_breach",
     "if outcome.tag() == OutcomeTag::InvariantBreach {", "if false {", 0),
    ("E10_resolve_maps_unmapped_to_advance",
     "matrix(phase, plan, outcome).ok_or(EngineRefusal::Unmapped { phase, plan, outcome })",
     "Ok(matrix(phase, plan, outcome).unwrap_or(Continuation::Advance))", 0),
    ("E11_step_bypasses_resolve",
     "let continuation = resolve(phase, kind, out.kind())?;",
     "let continuation = matrix(phase, kind, out.kind()).unwrap_or(Continuation::Advance);", 0),
    ("E12_gate_receipt_document", "if receipt.document_id != expect_doc {", "if false {", 0),
    ("E13_gate_receipt_hash", "} else if receipt.envelope_hash != expect_hash {", "} else if false {", 0),
    ("E14_gate_envelope_hash", "} else if envelope.hash != expect_hash {", "} else if false {", 0),
    ("E15_gate_receipt_binding", "} else if receipt.binding != expect_binding {", "} else if false {", 0),
    ("E16_gate_envelope_binding", "} else if envelope.binding != expect_binding {", "} else if false {", 0),
    ("E17_gate_result_ignored",
     "if let Some(cause) = incoherent {",
     "if let (Some(cause), false) = (incoherent, true) {", 0),
    ("E18_store_err_disposition_not_obeyed",
     "StoreErrDisposition::ThenRefusalTerminalise => {\n"
     "                self.terminalise(send_error_terminalise(request)).await\n"
     "            }",
     "StoreErrDisposition::ThenRefusalTerminalise => {\n"
     "                let _ = request;\n"
     "                Err(EngineRefusal::Store(e.0.clone()))\n"
     "            }", 0),
    ("E19_tx_d_failure_aborts_without_terminalise",
     "Err(e) => {\n"
     "                return self\n"
     "                    .after_store_err(Phase::P6PreCommit, PlanKind::SendIntent, e, request)\n"
     "                    .await\n"
     "            }",
     "Err(e) => return Err(EngineRefusal::Store(e.0)),", 0),
    ("E20_tx_e_failure_aborts_without_terminalise",
     "Stepped::StoreFailed(e) => {\n"
     "                        self.after_store_err(phase, PlanKind::Record, e, request).await\n"
     "                    }",
     "Stepped::StoreFailed(e) => Err(EngineRefusal::Store(e.0)),", 0),
    ("E21_terminalise_failure_swallowed",
     "Stepped::StoreFailed(e) => Err(EngineRefusal::Store(e.0)),",
     "Stepped::StoreFailed(_e) => " + FAKE_STEP + ",", 0),
    ("E22_abort_lane_terminalise_dropped",
     "self.terminalise(RefusalTerminalisePlan {\n"
     "            request,\n"
     "            event: \"INLINE_SIGN_FAIL\",\n"
     "            code: \"SIGN_INTERNAL\",\n"
     "        })\n"
     "        .await",
     "let _ = request;\n        " + FAKE_STEP, 0),
    ("E23_abort_failure_not_swallowed",
     "StoreErrDisposition::SwallowAndContinue => {}",
     "StoreErrDisposition::SwallowAndContinue => return Err(EngineRefusal::Store(e.0)),", 0),
    ("E24_send_error_event_literal",
     "RefusalTerminalisePlan { request, event: \"INLINE_SEND_ERROR\", code: \"SEND_INTERNAL\" }\n}\n\nimpl<S",
     "RefusalTerminalisePlan { request, event: \"INLINE_SEND_REJECT\", code: \"SEND_INTERNAL\" }\n}\n\nimpl<S", 0),
    ("E25_post_marker_event_literal",
     "request: f.request,\n                event: \"INLINE_SEND_ERROR\",",
     "request: f.request,\n                event: \"INLINE_SEND_REJECT\",", 0),
    ("E26_abort_event_literal",
     "event: \"INLINE_SIGN_FAIL\",\n            code: \"SIGN_INTERNAL\",\n        })",
     "event: \"INLINE_SEND_ERROR\",\n            code: \"SIGN_INTERNAL\",\n        })", 0),
    ("E27_post_marker_terminalise_in_wrong_phase",
     "self.run_terminalise(Phase::P7RWireRefused, ev.into_inbox_terminalise()).await",
     "self.run_terminalise(Phase::Refusal, ev.into_inbox_terminalise()).await", 0),
    ("E28_cas_tuple_document_not_from_receipt",
     "document_id: receipt.document_id,\n                attempt_no: receipt.attempt_no,",
     "document_id: DocumentId([0; 16]),\n                attempt_no: receipt.attempt_no,", 0),
    ("E29_cas_tuple_binding_not_from_receipt",
     "binding: receipt.binding,\n                reply,",
     "binding: DpsProtocolBinding { protocol_id: 0, ..receipt.binding },\n                reply,", 0),
    ("E30_wire_called_twice",
     "match dps.submit(&envelope).await {",
     "let _ = dps.submit(&envelope).await;\n        match dps.submit(&envelope).await {", 0),
    ("E31_request_id_not_carried_into_the_terminalise",
     "request: receipt.request_id,\n                    reservation_id: receipt.reservation_id,\n                    cause,\n                }))\n            }\n        }",
     "request: RequestId([0; 16]),\n                    reservation_id: receipt.reservation_id,\n                    cause,\n                }))\n            }\n        }", 0),
]


def executor_mutants():
    out = []
    for name, old, new, nth in EXECUTOR:
        n = SRC.count(old)
        assert n > nth, f"{name}: pattern found {n} time(s), need occurrence #{nth}"
        pos = -1
        for _ in range(nth + 1):
            pos = SRC.index(old, pos + 1)
        out.append((name, SRC[:pos] + new + SRC[pos + len(old):]))
    return out


BINDING = ("DpsProtocolBinding { protocol_id: 1, contract_version: 1, "
           "capability_profile_version: None, endpoint_config_revision: None }")
RECEIPT = ("SendIntentReceipt { reservation_id: ReservationId([0; 16]), document_id: DocumentId([0; 16]), "
           "request_id: RequestId([0; 16]), attempt_no: 1, authorized_generation: 1, "
           f"envelope_hash: EnvelopeHash([0; 32]), binding: {BINDING} }}")
# (name, body of a SIBLING module of `delivery`, expected error code or None = must compile)
PROBES = [
    ("S01_fabricate_observation_from_a_sibling_module",
     "pub fn f() -> RecordPlanV1 { RecordPlanV1 { authority: AttemptObservationFacts { "
     "reservation_id: ReservationId([0; 16]), document_id: DocumentId([0; 16]), attempt_no: 1, "
     f"authorized_generation: 1, envelope_hash: EnvelopeHash([0; 32]), binding: {BINDING}, "
     "reply: WireReply(0) }, node_effect: 0 } }", "E0451"),
    ("S02_fabricate_capability_from_a_sibling_module",
     f"pub fn f() -> AuthorizedSubmission {{ AuthorizedSubmission {{ receipt: {RECEIPT}, "
     f"envelope: BoundSignedEnvelope {{ bytes: vec![], binding: {BINDING}, hash: EnvelopeHash([0; 32]) }} }} }}",
     "E0451"),
    ("S03_fabricate_post_marker_refusal_from_a_sibling_module",
     "pub fn f() -> SubmitRefusedEvent { SubmitRefusedEvent::AfterMarkerNoCall(UnobservedStartedFacts { "
     "request: RequestId([0; 16]), reservation_id: ReservationId([0; 16]), cause: \"x\" }) }", "E0451"),
    ("S04_clone_observation",
     "pub fn f(a: AttemptObservationFacts) -> (AttemptObservationFacts, AttemptObservationFacts) "
     "{ (a.clone(), a) }", "E0599"),
    ("S05_clone_capability",
     "pub fn f(a: AuthorizedSubmission) -> (AuthorizedSubmission, AuthorizedSubmission) "
     "{ (a.clone(), a) }", "E0599"),
    ("S06_consume_observation_twice",
     "pub fn f(a: AttemptObservationFacts) { let _x = a.into_cas_tuple(); let _y = a.into_cas_tuple(); }",
     "E0382"),
    ("S07_lease_proof_outlives_the_guard",
     "pub fn f() -> FiscalNumber { let guard = String::new(); "
     "let token = AdapterLeaseToken::minted_by_adapter(&guard, FiscalNumber(1)); drop(guard); "
     "FnLeaseProof::of(&token).fiscal_number() }", "E0505"),
    ("S08_read_a_sealed_field",
     "pub fn f(a: &AttemptObservationFacts) -> i64 { a.attempt_no }", "E0616"),
    # Positive controls — these MUST compile, or every "fails to compile" above is meaningless.
    ("C01_control_hold_move_and_consume",
     "pub fn f(a: AttemptObservationFacts) -> RecordCasTuple { a.into_cas_tuple() }", None),
    ("C02_control_the_only_plan_from_a_refusal",
     "pub fn f(e: SubmitRefusedEvent) -> TransitionPlanV1 { e.into_inbox_terminalise() }", None),
    ("C03_control_lease_proof_inside_the_guard_scope",
     "pub fn f() -> FiscalNumber { let guard = String::new(); "
     "let token = AdapterLeaseToken::minted_by_adapter(&guard, FiscalNumber(1)); "
     "FnLeaseProof::of(&token).fiscal_number() }", None),
]


def run_probe(args):
    workdir, name, body, want = args
    source = SRC + "\n#[allow(dead_code)]\nmod probe {\n    use super::*;\n    " + body + "\n}\n"
    ok, stderr, _ = build(workdir, name, source, test=False)
    if want is None:
        return name, "compiles (control)", ok
    if ok:
        return name, f"COMPILES — expected {want}", False
    codes = sorted(set(re.findall(r"error\[(E\d+)\]", stderr)))
    return name, f"fails with {', '.join(codes) or 'no error code'} (expected {want})", codes == [want]


def main():
    if not os.path.exists(RUSTC):
        sys.exit("rustc not found in PATH or ~/.cargo/bin")
    workdir = tempfile.mkdtemp(prefix="spec6-measure-")
    failed = False
    try:
        version = subprocess.run([RUSTC, "--version"], capture_output=True, text=True).stdout.strip()
        print(f"toolchain: {version}")
        for label, flags in (("debug", []), ("release -O", ["-O"])):
            path = os.path.join(workdir, "baseline.rs")
            shutil.copy(SKELETON, path)
            binary = os.path.join(workdir, "baseline")
            c = subprocess.run([RUSTC, "--edition", "2021", "--test", *flags, path, "-o", binary],
                               capture_output=True, text=True)
            warnings = len(re.findall(r"^warning", c.stderr, flags=re.M))
            if c.returncode != 0:
                sys.exit(f"baseline ({label}) does not compile:\n{c.stderr}")
            r = subprocess.run([binary], capture_output=True, text=True)
            summary = re.search(r"test result: .*", r.stdout)
            print(f"baseline {label}: {summary.group(0) if summary else r.stdout[-200:]} "
                  f"[{warnings} compiler warning(s)]")
            failed |= r.returncode != 0 or warnings != 0

        delete, swap = matrix_mutants()
        passes = [("matrix-delete", delete), ("matrix-swap", swap),
                  ("disposition", disposition_mutants()), ("executor", executor_mutants())]
        with concurrent.futures.ThreadPoolExecutor(max_workers=os.cpu_count() or 4) as pool:
            for label, mutants in passes:
                results = list(pool.map(run_mutant, [(workdir, n, s) for n, s in mutants]))
                count = {k: sum(1 for _, v, _b in results if v == k)
                         for k in ("KILLED", "SURVIVOR", "UNVIABLE")}
                by_behaviour = sum(1 for _, _v, b in results if b)
                print(f"{label}: {len(results)} mutants — {count['KILLED']} killed, "
                      f"{count['SURVIVOR']} survive, {count['UNVIABLE']} unviable "
                      f"(killed by lane behaviour alone, double-entry tests skipped: {by_behaviour})")
                for name, verdict, _b in results:
                    if verdict != "KILLED":
                        print(f"    {verdict}: {name}")
                        failed = True
            probes = list(pool.map(run_probe, [(workdir, n, b, w) for n, b, w in PROBES]))
        print(f"probes: {len(probes)}")
        for name, text, ok in probes:
            print(f"    {'ok  ' if ok else 'FAIL'} {name}: {text}")
            failed |= not ok
    finally:
        shutil.rmtree(workdir, ignore_errors=True)
    print("RESULT:", "FAIL — see above" if failed else "every mutant killed, every probe as expected")
    sys.exit(1 if failed else 0)


if __name__ == "__main__":
    main()
