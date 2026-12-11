#!/usr/bin/env python3
"""Corpus differential, slice 1 — COMPARATOR.

Joins the reader's records (`commands.jsonl`: the command + WebCheck's result) with the
runner's (`ours.jsonl`: the gateway's verdict + the unsigned XML it made) and classifies:

  receipts (SELL / RETURN): identical | total differs | a tax line differs (field, rate
    letter, bucketed kopecks) | a payment differs | we refused (error code) |
    not reconstructible (reason) | not run
  service in/out: amount equal / differs
  per shift (Z): our Z sections vs WebCheck's Z XML (TXS per tax group, M per payment form,
    IO, NC, EPZ)

Representation differences that are known and not compared as divergences are COUNTED
separately (money as decimal hryvnias vs integer kopecks; WebCheck's change `RM`; WebCheck's
extra attributes).

PRIVACY: prints ONLY aggregate counts, field names, rate LETTERS, protocol codes and
bucketed deltas. Never an identifier, a text, a sum. Deterministic output.

  python3 -I scripts/corpus_diff/compare.py --rank 1
"""
from __future__ import annotations

import argparse
import json
import re
import sys
import xml.etree.ElementTree as ET
from collections import Counter, defaultdict
from decimal import Decimal, InvalidOperation
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
from wcnum import BadNumber, kop  # noqa: E402

ROOT = Path("/home/setter/mutation-runs/corpus-diff")
DECL = re.compile(r"^\s*<\?xml[^>]*\?>")


def bucket(delta: int) -> str:
    a = abs(delta)
    sign = "+" if delta > 0 else "-"
    if a == 0:
        return "0"
    if a == 1:
        return f"{sign}1"
    if a <= 5:
        return f"{sign}2..5"
    if a <= 100:
        return f"{sign}6..100"
    if a <= 10000:
        return f"{sign}101..10000"
    return f"{sign}>10000"


def ours_xml(latin1: str | None) -> ET.Element | None:
    if not latin1:
        return None
    text = latin1.encode("latin-1").decode("cp1251")
    try:
        return ET.fromstring(DECL.sub("", text, count=1))
    except ET.ParseError:
        return None


def ik(value) -> int | None:
    """Our XML: money as integer kopecks."""
    if value is None or str(value).strip() == "":
        return None
    try:
        return int(str(value).strip())
    except ValueError:
        return None


def wk(value) -> int | None:
    """WebCheck's XML: money as decimal hryvnias."""
    if value is None or str(value).strip() == "":
        return None
    try:
        return kop(value)
    except BadNumber:
        return None


def rate(value) -> Decimal | None:
    if value is None or str(value).strip() == "":
        return None
    try:
        return Decimal(str(value).strip())
    except InvalidOperation:
        return None


class Tally:
    """Counts per key; with `examples` > 0 also the first document numbers (`seq`) per key —
    the reader's ordinal, which `show_doc.py` resolves to the full document (LOCAL use)."""

    def __init__(self, examples: int = 0) -> None:
        self.c: Counter = Counter()
        self.examples = examples
        self.seqs: dict[str, list[int]] = defaultdict(list)
        self.seq: int | None = None

    def add(self, key: str, n: int = 1) -> None:
        self.c[key] += n
        if self.examples and self.seq is not None and len(self.seqs[key]) < self.examples:
            if self.seq not in self.seqs[key]:
                self.seqs[key].append(self.seq)

    def dump(self, prefix: str, title: str) -> None:
        keys = sorted(k for k in self.c if k.startswith(prefix))
        if not keys:
            return
        print(f"\n## {title}")
        for k in keys:
            ex = f"   e.g. seq {self.seqs[k]}" if self.examples and self.seqs.get(k) else ""
            print(f"{self.c[k]:9d}  {k[len(prefix):]}{ex}")


def compare_receipt(wc: dict, ours: ET.Element, letters: dict, t: Tally) -> list[str]:
    """Divergence classes of one issued receipt (empty = identical)."""
    classes: list[str] = []
    c = ours.find("DAT/C")
    e = c.find("E") if c is not None else None
    if e is None:
        return ["our XML has no C/E"]
    # total
    d = (ik(e.get("SM")) or 0) - wc["total"]
    if d:
        classes.append(f"total differs {bucket(d)}")
    # tax lines, keyed by tax group number
    ours_tx = {x.get("TX"): x for x in e.findall("TX")}
    wc_tx = {x["tx"]: x for x in wc["tax"]}
    for tx in sorted(set(ours_tx) | set(wc_tx), key=str):
        letter = letters.get(tx, "?")
        if tx not in ours_tx:
            classes.append(f"tax line only in WebCheck [{letter}]")
            continue
        if tx not in wc_tx:
            classes.append(f"tax line only ours [{letter}]")
            continue
        o, w = ours_tx[tx], wc_tx[tx]
        for f in ("TXSM", "DTSM"):
            od, wd = ik(o.get(f)), wk(w.get(f.lower()))
            if od is None and wd in (None, 0):
                t.add(f"repr:tax {f} absent ours, zero/absent WebCheck")
                continue
            if (od or 0) != (wd or 0):
                classes.append(f"tax {f} differs [{letter}] {bucket((od or 0) - (wd or 0))}")
        for f in ("TXPR", "DTPR"):
            if rate(o.get(f)) != rate(w.get(f.lower())):
                classes.append(f"tax {f} (rate) differs [{letter}]")
        for f in ("TXAL", "TXTY"):
            if (o.get(f) or "0") != (w.get(f.lower()) or "0"):
                classes.append(f"tax {f} differs [{letter}]")
    # payments, keyed by the form's name (net of change on WebCheck's side)
    ours_m: dict = defaultdict(lambda: [0, set()])
    for m in c.findall("M"):
        ours_m[m.get("NM")][0] += ik(m.get("SM")) or 0
        ours_m[m.get("NM")][1].add(m.get("T"))
    wc_m: dict = defaultdict(lambda: [0, set()])
    for m in wc["payments"]:
        net = m["sm"] - m["rm"]
        if m["rm"]:
            t.add("repr:payment WebCheck M.SM includes change, RM carried (we carry the net)")
        if net == 0:
            continue
        wc_m[m["nm"]][0] += net
        wc_m[m["nm"]][1].add(m["t"])
    for nm in sorted(set(ours_m) | set(wc_m), key=str):
        if nm not in ours_m:
            classes.append("payment form only in WebCheck")
        elif nm not in wc_m:
            classes.append("payment form only ours")
        else:
            d = ours_m[nm][0] - wc_m[nm][0]
            if d:
                classes.append(f"payment sum differs {bucket(d)}")
            if ours_m[nm][1] != wc_m[nm][1]:
                classes.append(
                    f"payment T differs (ours {sorted(ours_m[nm][1])} WebCheck {sorted(wc_m[nm][1])})")
    return classes


def compare_z(wc: dict, ours: ET.Element, letters: dict, t: Tally) -> list[str]:
    classes: list[str] = []
    z = ours.find("DAT/Z")
    if z is None:
        return ["our XML has no Z"]
    o_txs = {x.get("TX"): x for x in z.findall("TXS")}
    w_txs = {x["tx"]: x for x in wc["txs"]}
    for tx in sorted(set(o_txs) | set(w_txs), key=str):
        letter = letters.get(tx, "?")
        if tx not in o_txs:
            w = w_txs[tx]
            zero = all((wk(w.get(f)) or 0) == 0 for f in ("smi", "smo"))
            classes.append(f"Z TXS only in WebCheck [{letter}] {'zero turnover' if zero else 'NONZERO turnover'}")
            continue
        if tx not in w_txs:
            classes.append(f"Z TXS only ours [{letter}]")
            continue
        o, w = o_txs[tx], w_txs[tx]
        for f in ("SMI", "SMO", "TXI", "TXO"):
            d = (ik(o.get(f)) or 0) - (wk(w.get(f.lower())) or 0)
            if d:
                classes.append(f"Z TXS {f} differs [{letter}] {bucket(d)}")
        for f in ("DTI", "DTO"):
            if o.get(f) is None:
                wd = wk(w.get(f.lower()))
                if wd:
                    # DPS allows omitting TXI/TXO/DTI/DTO only when the amount is zero.
                    classes.append(f"Z TXS {f} (excise turnover) missing in ours, nonzero in WebCheck [{letter}]")
                else:
                    t.add(f"repr:Z TXS {f} absent ours; WebCheck zero")
            elif (ik(o.get(f)) or 0) != (wk(w.get(f.lower())) or 0):
                classes.append(f"Z TXS {f} differs [{letter}]")
        for f in ("TXPR", "DTPR"):
            if rate(o.get(f)) != rate(w.get(f.lower())):
                classes.append(f"Z TXS {f} (rate) differs [{letter}]")
    o_m = {m.get("NM"): m for m in z.findall("M")}
    w_m = {m["nm"]: m for m in wc["m"]}
    for nm in sorted(set(o_m) | set(w_m), key=str):
        if nm not in o_m:
            w = w_m[nm]
            zero = all((wk(w.get(f)) or 0) == 0 for f in ("smi", "smo"))
            if zero:
                t.add("repr:Z M zero-turnover form listed by WebCheck only")
            else:
                classes.append("Z M form only in WebCheck (NONZERO)")
            continue
        if nm not in w_m:
            classes.append("Z M form only ours")
            continue
        o, w = o_m[nm], w_m[nm]
        for f in ("SMI", "SMO"):
            d = (ik(o.get(f)) or 0) - (wk(w.get(f.lower())) or 0)
            if d:
                classes.append(f"Z M {f} differs {bucket(d)}")
        if o.get("T") != w.get("t"):
            classes.append(f"Z M T differs (ours {o.get('T')} WebCheck {w.get('t')})")
    o_io = z.findall("IO")
    w_io = wc["io"]
    o_in = sum(ik(x.get("SMI")) or 0 for x in o_io)
    o_out = sum(ik(x.get("SMO")) or 0 for x in o_io)
    w_in = sum(wk(x.get("smi")) or 0 for x in w_io)
    w_out = sum(wk(x.get("smo")) or 0 for x in w_io)
    if not o_io and w_io and w_in == 0 and w_out == 0:
        t.add("repr:Z IO zero, listed by WebCheck only")
    else:
        o_nm = sorted({(x.get("NM") or "").strip() for x in o_io})
        w_nm = sorted({(x.get("nm") or "").strip() for x in w_io})
        if o_io and w_io and o_nm != w_nm:
            classes.append(f"Z IO NM differs (ours {o_nm} WebCheck {w_nm})")
        if o_in != w_in:
            classes.append(f"Z IO SMI differs {bucket(o_in - w_in)}")
        if o_out != w_out:
            classes.append(f"Z IO SMO differs {bucket(o_out - w_out)}")
    nc = z.find("NC")
    if wc["nc"] is not None:
        if nc is None:
            classes.append("Z NC only in WebCheck")
        else:
            for f in ("NI", "NO"):
                d = (ik(nc.get(f)) or 0) - (ik(wc["nc"][f.lower()]) or 0)
                if d:
                    classes.append(f"Z NC {f} (count) differs {bucket(d)}")
    epz = z.find("EPZ")
    if wc["epz"] is not None and epz is None:
        zero = all((ik(wc["epz"].get(f)) or 0) == 0 for f in ("epc", "epcs")) and \
            (wk(wc["epz"].get("epsm")) or 0) == 0
        t.add(f"repr:Z EPZ listed by WebCheck only ({'zero' if zero else 'NONZERO'})")
    elif wc["epz"] is None and epz is not None:
        classes.append("Z EPZ only ours")
    return classes


def main(argv: list[str]) -> int:
    ap = argparse.ArgumentParser()
    ap.add_argument("--rank", type=int, required=True)
    ap.add_argument("--examples", type=int, default=0,
                    help="list the first N document numbers (seq) per class — local use")
    args = ap.parse_args(argv)
    d = ROOT / f"rank{args.rank}"
    t = Tally(args.examples)
    with open(d / "commands.jsonl", encoding="utf-8") as f:
        header = json.loads(f.readline())["register"]
        records = [json.loads(line) for line in f]
    letters = {str(g["tx_num"]): g["letter"] for g in header["tax_groups"]}
    ours: dict[int, dict] = {}
    with open(d / "ours.jsonl", encoding="utf-8") as f:
        for line in f:
            if not line.endswith("\n"):
                break  # the runner is still writing this line
            r = json.loads(line)
            ours[r["seq"]] = r
    # A shift whose Z cannot match: one of its money documents was not reconstructed, not
    # run, or refused by us — its Z divergences are artefacts of that, counted apart.
    tainted: set = set()
    for rec in records:
        if rec.get("kind") in ("SELL", "RETURN", "SERVICE_OUT", "SERVICE_IN", "SERVICE"):
            o = ours.get(rec["seq"])
            if rec.get("skip") or o is None or o.get("dto_refused") or not o.get("ok"):
                tainted.add(rec.get("shift"))
    for rec in records:
        t.seq = rec["seq"]
        kind = rec.get("kind")
        o = ours.get(rec["seq"])
        if kind == "MODE_DOC":
            t.add("docs:mode documents (offline begin/end, code request) — not driven by design")
            continue
        if rec.get("skip"):
            t.add(f"docs:{kind} not reconstructible: {rec['skip']}")
            if kind in ("SELL", "RETURN"):
                t.add(f"rcpt:not reconstructible: {rec['skip']}")
            continue
        if o is None:
            t.add(f"docs:{kind} not run")
            if kind in ("SELL", "RETURN"):
                t.add("rcpt:not run")
            continue
        if o.get("dto_refused"):
            t.add(f"docs:{kind} DTO refused the command shape")
            continue
        if not o["ok"]:
            t.add(f"docs:{kind} we refuse: {o['error_code']}")
            if kind in ("SELL", "RETURN"):
                t.add(f"rcpt:we refuse what WebCheck accepted: {o['error_code']}")
            continue
        t.add(f"docs:{kind} issued ({o.get('doc_state')})")
        x = ours_xml(o.get("xml"))
        if kind in ("SELL", "RETURN"):
            for n in rec.get("notes", []):
                t.add(f"note:{n}")
            if x is None:
                t.add("rcpt:issued but our XML unreadable")
                continue
            classes = compare_receipt(rec["webcheck"], x, letters, t)
            if not classes:
                t.add("rcpt:identical")
            else:
                t.add("rcpt:diverges (≥1 class)")
                for cl in sorted(set(classes)):
                    t.add(f"class:{cl}")
                key = "+".join(sorted(set(classes)))
                t.add(f"combo:{key}")
        elif kind in ("SERVICE_OUT", "SERVICE_IN"):
            tag = "O" if kind == "SERVICE_OUT" else "I"
            el = x.find(f"DAT/C/{tag}") if x is not None else None
            dd = (ik(el.get("SM")) if el is not None else 0) - rec["webcheck"]["total"]
            t.add(f"svc:{kind} amount {'equal' if dd == 0 else 'differs ' + bucket(dd)}")
        elif kind == "Z_REPORT":
            if x is None:
                t.add("z:issued but our XML unreadable")
                continue
            classes = compare_z(rec["webcheck"], x, letters, t)
            scope = ("shift with a skipped/refused money document" if rec.get("shift") in tainted
                     else "clean shift")
            if not classes:
                t.add(f"z:identical ({scope})")
            else:
                t.add(f"z:diverges (≥1 class) ({scope})")
                for cl in sorted(set(classes)):
                    t.add(f"zclass:{scope}: {cl}")
    rc = t.c
    receipts = sum(v for k, v in rc.items() if k.startswith("rcpt:"))
    run = sum(v for k, v in rc.items() if k.startswith("rcpt:")
              and not k.startswith("rcpt:not reconstructible") and k != "rcpt:not run")
    rebuilt = receipts - sum(v for k, v in rc.items() if k.startswith("rcpt:not reconstructible"))
    issued = rc["rcpt:identical"] + rc["rcpt:diverges (≥1 class)"]
    print(f"# Corpus differential — register rank {args.rank}")
    print(f"receipts={receipts} reconstructed={rebuilt} ({100 * rebuilt / max(receipts, 1):.2f}%) "
          f"run={run} ({100 * run / max(receipts, 1):.2f}%) issued={issued} "
          f"identical={rc['rcpt:identical']} ({100 * rc['rcpt:identical'] / max(issued, 1):.2f}% of issued)")
    t.dump("docs:", "Documents by kind and verdict")
    t.dump("rcpt:", "Receipts")
    t.dump("class:", "Receipt divergence classes (a receipt may have several)")
    t.dump("combo:", "Receipt divergence combinations")
    t.dump("svc:", "Service in/out")
    t.dump("z:", "Z reports")
    t.dump("zclass:", "Z divergence classes")
    t.dump("repr:", "Known representation differences (counted, not divergences)")
    t.dump("note:", "Reconstruction notes")
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
