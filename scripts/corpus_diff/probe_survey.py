#!/usr/bin/env python3
"""Per-register feature survey (corpus differential): which registers exercise VAT, excise,
several tax groups per receipt, mixed payments, returns — so the next slices pick registers
that test something. Aggregates only; registers named by rank; tax groups by LETTER.

  python3 -I scripts/corpus_diff/probe_survey.py
"""
from __future__ import annotations

import sys
from collections import Counter
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
from probe_schema import open_ro, ranked  # noqa: E402
from probe_xml import parse  # noqa: E402
from wcnum import BadNumber, kop  # noqa: E402


def nonzero(v) -> bool:
    try:
        return v not in (None, "") and kop(v) != 0
    except BadNumber:
        return False


def main() -> int:
    for rank, path, counts in ranked():
        if counts["ksef"] <= 0:
            continue
        conn = open_ro(path)
        letters = {str(i): str(n) for i, n in conn.execute("SELECT ID, NAME FROM TAXES")}
        c: Counter = Counter()
        groups: Counter = Counter()
        for doctype, xml in conn.execute("SELECT DocType, checkxml FROM ksef"):
            c[f"doctype {doctype}"] += 1
            if doctype not in (0, 1):
                continue
            root = parse(xml or "")
            chk = root.find("DAT/C") if root is not None else None
            if chk is None:
                continue
            e = chk.find("E")
            txs = e.findall("TX") if e is not None else []
            c["receipts"] += 1
            c["VAT>0"] += any(nonzero(t.get("TXSM")) for t in txs)
            c["excise>0"] += any(nonzero(t.get("DTSM")) for t in txs)
            c["several tax groups"] += len({p.get("TX") for p in chk.findall("P")}) > 1
            c["excise stamps"] += any(p.find("CA") is not None for p in chk.findall("P"))
            c["mixed payment"] += len([m for m in chk.findall("M") if nonzero(m.get("SM"))]) > 1
            c["weighed line"] += any(not (p.get("Q") or "").endswith(".000")
                                     for p in chk.findall("P"))
            for t in txs:
                groups[letters.get(t.get("TX"), "?")] += 1
        conn.close()
        n = max(c["receipts"], 1)
        feats = " ".join(f"{k}={100 * c[k] / n:.1f}%" for k in
                         ("VAT>0", "excise>0", "several tax groups", "excise stamps",
                          "mixed payment", "weighed line"))
        dts = " ".join(f"{k.split()[1]}:{v}" for k, v in sorted(c.items()) if k.startswith("doctype"))
        gl = " ".join(f"{k}:{v}" for k, v in sorted(groups.items()))
        print(f"rank={rank:2d} receipts={c['receipts']} {feats}\n         groups[{gl}] doctypes[{dts}]")
    return 0


if __name__ == "__main__":
    sys.exit(main())
