#!/usr/bin/env python3
"""Which tax formula reproduces WebCheck's receipt tax lines (E/TX: TXSM, DTSM)?

Runs on WebCheck's XML alone (no gateway run needed): for every tax line, recompute the tax
from the group's turnover with candidate formulas, all rounded the way WebCheck rounds money
(the digit cascade of `round_like_webcheck`, `rust/prro/src/xml/mod.rs`), and count matches.

  gateway  — TXAL 2: dtsm = g·d/(100+d); txsm = (g − dtsm_ROUNDED)·r/(100+r)  (calc_tax today)
  exact    — TXAL 2: dtsm as above;      txsm = (g − dtsm_EXACT)·r/(100+r)
             = g·r/(100+r)·100/(100+d)
TXAL 0: txsm = g·r/(100+r) for both.

Aggregates only.   python3 -I scripts/corpus_diff/probe_tax.py [--rank N]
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
from wcnum import BadNumber, kop  # noqa: E402


def round_like_webcheck(x: Fraction) -> int:
    """Kopecks: half-up at 7 decimals of a kopeck, then drop 7 digits one at a time (each
    half-up) — the port of `round_like_webcheck` (exact integer arithmetic)."""
    sign = -1 if x < 0 else 1
    m = abs(x)
    n = (m * 2 * 10_000_000 + 1) // 2  # round half-up at 1e-7 kopeck
    n = int(n)
    for _ in range(7):
        n = (n + 5) // 10
    return sign * n


def main(argv: list[str]) -> int:
    ap = argparse.ArgumentParser()
    ap.add_argument("--rank", type=int)
    args = ap.parse_args(argv)
    for rank, path, counts in ranked():
        if counts["ksef"] <= 0 or (args.rank and rank != args.rank):
            continue
        c: Counter = Counter()
        conn = open_ro(path)
        for (xml,) in conn.execute("SELECT checkxml FROM ksef WHERE DocType IN (0, 1)"):
            root = parse(xml or "")
            chk = root.find("DAT/C") if root is not None else None
            if chk is None or chk.find("E") is None:
                continue
            # the group's turnover: Σ over its lines of what was charged (E = Σ charged)
            adj: Counter = Counter()
            for x in chk.findall("D"):
                adj[x.get("NI")] -= kop(x.get("SM"))
            for x in chk.findall("S"):
                adj[x.get("NI")] += kop(x.get("SM"))
            e_sm = kop(chk.find("E").get("SM"))
            ps = chk.findall("P")
            std = sum(kop(p.get("SM")) + adj.get(p.get("N"), 0) for p in ps)
            netted = std != e_sm
            g_by_tx: Counter = Counter()
            for p in ps:
                g_by_tx[p.get("TX")] += kop(p.get("SM")) + (0 if netted else adj.get(p.get("N"), 0))
            for tx in chk.find("E").findall("TX"):
                try:
                    txal = int(tx.get("TXAL") or 0)
                    r = Fraction(tx.get("TXPR") or "0")
                    d = Fraction(tx.get("DTPR") or "0")
                    w_tx, w_dt = kop(tx.get("TXSM")), kop(tx.get("DTSM") or "0")
                except (BadNumber, ValueError):
                    c["unparsed tax line"] += 1
                    continue
                g = g_by_tx.get(tx.get("TX"))
                if g is None:
                    c["tax line without lines of its group"] += 1
                    continue
                if r == 0 and d == 0:
                    c[f"TXAL={txal} zero rates: TXSM==0 {w_tx == 0} DTSM==0 {w_dt == 0}"] += 1
                    continue
                if txal == 0:
                    ours_tx = round_like_webcheck(Fraction(g) * r / (100 + r))
                    c[f"TXAL=0 r>0: TXSM match {ours_tx == w_tx}"] += 1
                elif txal == 2:
                    dt_exact = Fraction(g) * d / (100 + d)
                    dt = round_like_webcheck(dt_exact)
                    gw = round_like_webcheck((Fraction(g) - dt) * r / (100 + r))
                    ex = round_like_webcheck((Fraction(g) - dt_exact) * r / (100 + r))
                    c[f"TXAL=2 DTSM match {dt == w_dt}"] += 1
                    c[f"TXAL=2 r={'>0' if r else '0'}: gateway formula TXSM match {gw == w_tx}; "
                      f"exact formula match {ex == w_tx}"] += 1
                else:
                    c[f"TXAL={txal} (not examined)"] += 1
        conn.close()
        print(f"== rank {rank}")
        for k in sorted(c):
            print(f"{c[k]:9d}  {k}")
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
