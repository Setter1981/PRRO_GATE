#!/usr/bin/env python3
"""Which source reconstructs a receipt's INPUT faithfully: WebCheck's parsed tables
(CHECKHEAD / CHECKBODY / CHECKPAY) or the XML it sent (`ksef.checkxml`)?

PRIVACY: prints only aggregate counts and agreement rates. Never a value.

  python3 -I scripts/corpus_diff/probe_consistency.py --rank 1
"""
from __future__ import annotations

import argparse
import sys
from collections import Counter

from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
from probe_schema import open_ro, ranked  # noqa: E402
from probe_xml import parse  # noqa: E402
from wcnum import kop, milli, xk, xm  # noqa: E402,F401


def bucket(delta: int) -> str:
    a = abs(delta)
    if a == 0:
        return "0"
    if a == 1:
        return "±1"
    if a <= 5:
        return "±2..5"
    if a <= 100:
        return "±6..100"
    return ">100"


def main(argv: list[str]) -> int:
    ap = argparse.ArgumentParser()
    ap.add_argument("--rank", type=int, required=True)
    args = ap.parse_args(argv)
    path = next(p for r, p, _ in ranked() if r == args.rank)
    conn = open_ro(path)
    c: Counter = Counter()
    letter_tx: Counter = Counter()
    payform_t: Counter = Counter()
    heads = {}
    for hid, otn, total, doctype in conn.execute(
        "SELECT ID, ORDERTAXNUM, TOTALSUM, DOCTYPE FROM CHECKHEAD"
    ):
        heads[otn] = (hid, total, doctype)
    bodies: dict[int, list] = {}
    for chk, code, amount, price, letter, cost, name in conn.execute(
        "SELECT CHECKID, CODE, AMOUNT, PRICE, LETTER, COST, GOODSNAME FROM CHECKBODY ORDER BY ID"
    ):
        bodies.setdefault(chk, []).append((code, amount, price, letter, cost, name))
    pays: dict[int, list] = {}
    for chk, form, total in conn.execute(
        "SELECT CHECKID, PAYMENTFORM, TOTALSUM FROM CHECKPAY ORDER BY ID"
    ):
        pays.setdefault(chk, []).append((form, total))
    payforms = {name: (pid, iscash) for pid, name, iscash in
                conn.execute("SELECT ID, NAME, ISCASH FROM PayForms")}
    for pid, iscash in sorted(payforms.values()):
        print(f"PayForms id={pid} iscash={iscash}")

    for doctype, fid, xml in conn.execute(
        "SELECT DocType, checkidficscal, checkxml FROM ksef WHERE DocType IN (0, 1) ORDER BY ID"
    ):
        c[f"ksef.doctype={doctype}"] += 1
        root = parse(xml)
        chk = root.find("DAT/C")
        ps = chk.findall("P")
        ds = chk.findall("D")
        ss = chk.findall("S")
        ms = chk.findall("M")
        e = chk.find("E")
        e_sm = xk(e.get("SM"))
        # XML self-consistency
        p_sum = sum(xk(p.get("SM")) for p in ps)
        d_sum = sum(xk(d.get("SM")) for d in ds)
        s_sum = sum(xk(s.get("SM")) for s in ss)
        c[f"xml: E.SM == ΣP-ΣD+ΣS: {e_sm == p_sum - d_sum + s_sum}"] += 1
        m_sum = sum(xk(m.get("SM")) for m in ms)
        c[f"xml: ΣM.SM - E.SM bucket {bucket(m_sum - e_sm)}"] += 1
        rm = [xk(m.get("RM")) for m in ms if m.get("RM") is not None]
        if rm:
            c[f"xml: has M.RM; ΣM.SM - E.SM - ΣRM bucket {bucket(m_sum - e_sm - sum(rm))}"] += 1
            c[f"xml: has M.RM; ΣM.SM - E.SM + ΣRM bucket {bucket(m_sum - e_sm + sum(rm))}"] += 1
        c[f"xml: E.CS == E.SM: {e.get('CS') == e.get('SM')}"] += 1
        c[f"xml: tx groups per receipt = {len({p.get('TX') for p in ps})}, E/TX count = {len(e.findall('TX'))}"] += 1
        p_ns = {p.get("N") for p in ps}
        c[f"xml: every D/S NI names a P: {all(x.get('NI') in p_ns for x in ds + ss)}"] += 1
        per_line = Counter(x.get("NI") for x in ds + ss)
        c[f"xml: max D/S per line = {max(per_line.values(), default=0)}"] += 1
        for p in ps:
            q, prc, sm = xm(p.get("Q")), xk(p.get("PRC")), xk(p.get("SM"))
            prod = q * prc
            half_up = (prod + 500) // 1000
            c[f"xml line: P.SM - halfup(Q*PRC) bucket {bucket(sm - half_up)}"] += 1
            if prod % 1000 == 500:
                c[f"xml line: exact .5 kop tie; P.SM == halfup: {sm == half_up}"] += 1
            c[f"xml line: C numeric: {p.get('C', '').strip().isdigit()}"] += 1
            c[f"xml line: CD empty: {not p.get('CD')}; CZD empty: {not p.get('CZD')}"] += 1
        # tables
        head = heads.get(fid)
        if head is None:
            c["tables: no CHECKHEAD for this receipt"] += 1
            continue
        hid, total, hdt = head
        c[f"tables: CHECKHEAD.TOTALSUM == E.SM: {kop(total) == e_sm}"] += 1
        body = bodies.get(hid, [])
        c[f"tables: line count equal: {len(body) == len(ps)}"] += 1
        if len(body) == len(ps):
            adj: dict[str, int] = Counter()
            for x in ds:
                adj[x.get("NI")] -= xk(x.get("SM"))
            for x in ss:
                adj[x.get("NI")] += xk(x.get("SM"))
            for (code, amount, price, letter, cost, name), p in zip(body, ps):
                c[f"tables line: AMOUNT==Q: {milli(amount) == xm(p.get('Q'))}"] += 1
                c[f"tables line: PRICE==PRC: {kop(price) == xk(p.get('PRC'))}"] += 1
                c[f"tables line: CODE==C: {str(code).strip() == p.get('C', '').strip()}"] += 1
                c[f"tables line: NAME==NM: {str(name) == p.get('NM')}"] += 1
                net = xk(p.get("SM")) + adj.get(p.get("N"), 0)
                c[f"tables line: COST==P.SM: {kop(cost) == xk(p.get('SM'))}"] += 1
                c[f"tables line: COST==P.SM-D+S: {kop(cost) == net}"] += 1
                letter_tx[(letter, p.get("TX"))] += 1
        nz = [(f, t) for f, t in pays.get(hid, []) if kop(t) != 0]
        c[f"tables: nonzero CHECKPAY rows == M count: {len(nz) == len(ms)}"] += 1
        if len(nz) == len(ms):
            ok = all(kop(t) == xk(m.get("SM")) for (f, t), m in zip(nz, ms))
            c[f"tables: CHECKPAY sums == M.SM in order: {ok}"] += 1
            names = all(f == m.get("NM") for (f, t), m in zip(nz, ms))
            c[f"tables: PAYMENTFORM == M.NM: {names}"] += 1
            for (f, t), m in zip(nz, ms):
                pid, iscash = payforms.get(f, (None, None))
                payform_t[(pid, iscash, m.get("T"))] += 1
    conn.close()
    for k in sorted(c):
        print(f"{c[k]:8d}  {k}")
    for (letter, tx), n in sorted(letter_tx.items()):
        print(f"{n:8d}  LETTER={letter} -> P.TX={tx}")
    for (pid, iscash, t), n in sorted(payform_t.items(), key=str):
        print(f"{n:8d}  PayForms.id={pid} iscash={iscash} -> M.T={t}")
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
