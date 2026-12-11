#!/usr/bin/env python3
"""How WebCheck's line sum (P.SM) and receipt total (E.SM) relate to quantity × price and
the discount rows — aggregate shapes only (corpus differential, slice 1).

PRIVACY: prints counts per relation class. Never a value.
"""
from __future__ import annotations

import argparse
import sys
from collections import Counter
from fractions import Fraction
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
from probe_schema import open_ro, ranked  # noqa: E402
from probe_xml import parse  # noqa: E402
from wcnum import xk, xm  # noqa: E402


def ratio_class(sm: int, exact: Fraction) -> str:
    if exact == 0:
        return "q*prc=0"
    r = Fraction(sm) / exact
    for name, target in (("x1", 1), ("x1000", 1000), ("x0.001", Fraction(1, 1000)),
                         ("x100", 100), ("x0.01", Fraction(1, 100)), ("x10", 10),
                         ("x0.1", Fraction(1, 10))):
        if abs(r - target) <= Fraction(target, 100):
            return f"≈{name}"
    return "other"


def main(argv: list[str]) -> int:
    ap = argparse.ArgumentParser()
    ap.add_argument("--rank", type=int, required=True)
    args = ap.parse_args(argv)
    path = next(p for r, p, _ in ranked() if r == args.rank)
    conn = open_ro(path)
    c: Counter = Counter()
    for doctype, xml in conn.execute(
        "SELECT DocType, checkxml FROM ksef WHERE DocType IN (0, 1) ORDER BY ID"
    ):
        chk = parse(xml).find("DAT/C")
        ps, ds, ss = chk.findall("P"), chk.findall("D"), chk.findall("S")
        adj = Counter()
        for x in ds:
            adj[x.get("NI")] -= xk(x.get("SM"))
        for x in ss:
            adj[x.get("NI")] += xk(x.get("SM"))
        bad_lines = 0
        for p in ps:
            q, prc, sm = xm(p.get("Q")), xk(p.get("PRC")), xk(p.get("SM"))
            exact = Fraction(q * prc, 1000)
            half_up = (q * prc + 500) // 1000
            if sm == half_up:
                continue
            bad_lines += 1
            has_adj = p.get("N") in adj
            c[f"line P.SM≠halfup: sign={'+' if sm > half_up else '-'} has D/S={has_adj} "
              f"ratio {ratio_class(sm, exact)} floor-match={sm == (q * prc) // 1000} "
              f"q-integral={q % 1000 == 0}"] += 1
            if has_adj:
                c[f"line P.SM≠halfup with D/S: P.SM+adj == halfup: {sm + adj[p.get('N')] == half_up}; "
                  f"P.SM == halfup+adj: {sm == half_up + adj[p.get('N')]}"] += 1
        e_sm = xk(chk.find("E").get("SM"))
        sp = sum(xk(p.get("SM")) for p in ps)
        sd = sum(xk(x.get("SM")) for x in ds)
        s_s = sum(xk(x.get("SM")) for x in ss)
        if e_sm != sp - sd + s_s:
            c[f"receipt E≠ΣP-ΣD+ΣS: has bad line={bad_lines > 0}; E==ΣP: {e_sm == sp}; "
              f"E==ΣP-ΣD: {e_sm == sp - sd}; E==ΣP+ΣS: {e_sm == sp + s_s}; "
              f"has D={bool(ds)} has S={bool(ss)}"] += 1
            exact_total = sum(Fraction(xm(p.get('Q')) * xk(p.get('PRC')), 1000) for p in ps)
            c[f"receipt E≠ΣP-ΣD+ΣS: E == halfup(Σ exact q*prc) - ΣD + ΣS: "
              f"{e_sm == int((exact_total + Fraction(1, 2)) // 1) - sd + s_s}"] += 1
        else:
            c[f"receipt E==ΣP-ΣD+ΣS: has bad line={bad_lines > 0}"] += 1
    conn.close()
    for k in sorted(c):
        print(f"{c[k]:8d}  {k}")
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
