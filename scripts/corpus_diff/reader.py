#!/usr/bin/env python3
"""Corpus differential, slice 1 — READER.

One WebCheck production dump → a local JSONL of the gateway commands (`CanonicalCommand`,
the WebCheck-mirror dialect) that reproduce, in order, what the register did — each with
WebCheck's own result for it (the comparison target).

INPUT SOURCE: `ksef.checkxml`, the XML WebCheck sent. Chosen with evidence
(`probe_consistency.py`): the parsed tables drop every discount (`CHECKBODY.COST` equals the
line's full price `P.SM`, there is no discount column) and part of the receipts have no
`CHECKHEAD` row at all; the XML carries lines, quantity, price, discount/markup rows, tax
group numbers and payments, and `checkxml` is exactly what DPS accepted.

What the 1C call carried that is reconstructed: per line quantity, price, tax group, the
article code and the sum charged (→ discount / markup = full price − sum charged, the
mirror's derivation); payments per form with the amount charged (change, `RM`, is NOT part
of the input — WebCheck derives it from the tendered amount). NOT reconstructed: the card
terminal's requisites (not sent; payments are compared by form and amount), header/footer
text, the tendered amount.

PRIVACY: real content goes ONLY to the output file under /home/setter/mutation-runs/
corpus-diff/ (mode 700). Stdout gets aggregate counts. The register is named by RANK.

  python3 -I scripts/corpus_diff/reader.py --rank 1
"""
from __future__ import annotations

import argparse
import json
import os
import sys
import time
from collections import Counter
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
from probe_schema import open_ro, ranked  # noqa: E402
from probe_xml import parse  # noqa: E402
from wcnum import BadNumber, xk, xm  # noqa: E402

OUT_ROOT = Path("/home/setter/mutation-runs/corpus-diff")
# The gateway side never sees the real fiscal number or cashier: a test FN, a test cashier.
TEST_FN = "9000000001"
TEST_CASHIER = "corpus-cashier"
SCHEMA_VERSION = "1.0"

# ksef.DocType → what it is (U0 + the probe: C@T per DocType).
DOC_SELL, DOC_RETURN, DOC_SERVICE_IN, DOC_SERVICE, DOC_OPEN = 0, 1, 3, 4, 8
DOC_OFFLINE_BEGIN, DOC_OFFLINE_END, DOC_CODES, DOC_Z = 9, 10, 12, 80


class NotReconstructible(Exception):
    def __init__(self, reason: str) -> None:
        super().__init__(reason)
        self.reason = reason


def envelope(seq: int, command_type: str, payload: dict) -> dict:
    return {
        "schema_version": SCHEMA_VERSION,
        "fiscal_number": TEST_FN,
        "command_type": command_type,
        "idempotency_key": f"corpus:{seq}",
        "cashier_id": TEST_CASHIER,
        "department": None,
        "return_check_number": None,
        "payload": payload,
    }


def empty_payload() -> dict:
    return {"direction": "SALE", "totals": {"sale_kopecks": 0, "return_kopecks": 0}}


def pay_type(form_id: int) -> dict:
    named = {1: "CASH", 2: "CASHLESS_1", 3: "CASHLESS_2", 4: "CASHLESS_3"}
    if form_id in named:
        return {"type": named[form_id]}
    return {"type": "FORM", "form_index": form_id}


def receipt(chk, is_return: bool, forms_by_name: dict[str, int]) -> tuple[dict, dict, list[str]]:
    """`<C T=0|1>` → (payload, webcheck result, notes). Raises NotReconstructible."""
    notes: list[str] = []
    ps, ds, ss, ms = chk.findall("P"), chk.findall("D"), chk.findall("S"), chk.findall("M")
    e = chk.find("E")
    e_sm = xk(e.get("SM"), "E.SM")
    if not ps:
        # (a payment row whose whole sum is change — M.SM == RM — pays nothing)
        paid_net = sum(xk(m.get("SM"), "M.SM") - (xk(m.get("RM"), "M.RM") if m.get("RM") else 0)
                       for m in ms)
        if paid_net or e_sm:
            raise NotReconstructible("NO_LINES")
        # An EMPTY receipt (no lines, no payment, total 0) that WebCheck sent and DPS
        # accepted: send it as it is — whether the gateway takes it is the result.
        notes.append("EMPTY_RECEIPT")
        totals = {"sale_kopecks": 0, "return_kopecks": 0}
        payload = {"direction": "RETURN" if is_return else "SALE", "goods": [],
                   "payments": [], "totals": totals}
        return payload, {"total": 0, "tax": [], "payments": []}, notes
    adj: Counter = Counter()
    per_line: Counter = Counter()
    for x in ds:
        adj[x.get("NI")] -= xk(x.get("SM"), "D.SM")
        per_line[x.get("NI")] += 1
    for x in ss:
        adj[x.get("NI")] += xk(x.get("SM"), "S.SM")
        per_line[x.get("NI")] += 1
    if max(per_line.values(), default=0) > 1:
        raise NotReconstructible("SEVERAL_ADJUSTMENTS_ON_A_LINE")
    if any(x.get("TR") not in (None, "0") for x in ds + ss):
        raise NotReconstructible("RECEIPT_LEVEL_ADJUSTMENT")
    # Which form WebCheck wrote is decided per RECEIPT by its total (E.SM is what DPS
    # accepted and the customer paid):
    #   standard: P.SM is quantity × price, the D/S rows apply on top — E = ΣP − ΣD + ΣS;
    #   netted:   P.SM is already the sum charged, the D/S rows are WebCheck's own residue
    #             against ITS quantity × price — E = ΣP.
    # Where both hold (no D/S, or ΣD = ΣS) the lines decide: a line whose P.SM is not
    # quantity × price (rounded half-up) is netted.
    p_sums = [xk(p.get("SM"), "P.SM") for p in ps]
    fulls = [(xm(p.get("Q"), "P.Q") * xk(p.get("PRC"), "P.PRC") + 500) // 1000 for p in ps]
    standard_total = sum(s + adj.get(p.get("N"), 0) for s, p in zip(p_sums, ps))
    netted_total = sum(p_sums)
    if standard_total == e_sm and netted_total == e_sm:
        netted = any(s != f for s, f in zip(p_sums, fulls))
    elif standard_total == e_sm:
        netted = False
    elif netted_total == e_sm:
        netted = True
    else:
        raise NotReconstructible("TOTAL_UNEXPLAINED")
    if netted and adj:
        notes.append("NETTED_LINE_FORM")
    goods = []
    net_total = 0
    for p, sm, full in zip(ps, p_sums, fulls):
        q, prc = xm(p.get("Q"), "P.Q"), xk(p.get("PRC"), "P.PRC")
        net = sm if netted else sm + adj.get(p.get("N"), 0)
        if not netted and sm != full:
            raise NotReconstructible("LINE_SUM_UNEXPLAINED")
        if net < 0:
            raise NotReconstructible("NEGATIVE_LINE")
        code = (p.get("C") or "").strip()
        if not code.isdigit():
            raise NotReconstructible("NON_NUMERIC_ITEM_CODE")
        tx = (p.get("TX") or "").strip()
        if not tx.isdigit():
            raise NotReconstructible("TAX_GROUP_NOT_NUMERIC")
        if p.get("TX1") not in (None, "", "0"):
            raise NotReconstructible("SECOND_TAX_GROUP")
        discount = None
        if full > net:
            discount = {"direction": "DISCOUNT", "name": "Знижка", "amount_kopecks": full - net}
        elif full < net:
            discount = {"direction": "MARKUP", "name": "Надбавка", "amount_kopecks": net - full}
        stamps = [ca.get("CA") for ca in p.findall("CA") if (ca.get("CA") or "").strip()]
        goods.append({
            "name": (p.get("NM") or "").strip() or "?",
            "uktzed": (p.get("CZD") or "").strip() or None,
            "quantity_milli": q,
            "price_kopecks": prc,
            "tax_group_1": int(tx),
            "tax_group_2": 0,
            "article_code": int(code),
            "discount": discount,
            "excise_stamps": stamps,
            "barcode": (p.get("CD") or "").strip() or None,
        })
        net_total += net
    assert net_total == e_sm

    payments = []
    wc_payments = []
    paid = 0
    for m in ms:
        sm = xk(m.get("SM"), "M.SM")
        rm = xk(m.get("RM"), "M.RM") if m.get("RM") not in (None, "") else 0
        wc_payments.append({"nm": m.get("NM"), "t": m.get("T"), "sm": sm, "rm": rm})
        if rm:
            notes.append("CHANGE_RM")
        amount = sm - rm
        if amount == 0:
            continue
        form = forms_by_name.get(m.get("NM"))
        if form is None:
            raise NotReconstructible("PAYMENT_FORM_UNKNOWN")
        payments.append({**pay_type(form), "amount_kopecks": amount})
        paid += amount
    if not payments:
        raise NotReconstructible("NO_PAYMENT")
    if paid != e_sm:
        raise NotReconstructible("PAYMENTS_NE_TOTAL")

    totals = ({"sale_kopecks": 0, "return_kopecks": e_sm} if is_return
              else {"sale_kopecks": e_sm, "return_kopecks": 0})
    payload = {
        "direction": "RETURN" if is_return else "SALE",
        "goods": goods,
        "payments": payments,
        "totals": totals,
    }
    wc = {
        "total": e_sm,
        "tax": [
            {k.lower(): tx.get(k) for k in ("TX", "TXPR", "TXSM", "DTPR", "DTSM", "TXAL", "TXTY")}
            for tx in e.findall("TX")
        ],
        "payments": wc_payments,
    }
    return payload, wc, notes


def z_result(z) -> dict:
    return {
        "txs": [{k.lower(): t.get(k) for k in ("TX", "N", "SMI", "SMO", "TXI", "TXO", "DTI", "DTO",
                                                 "TXPR", "DTPR", "TXAL", "TXTY")}
                for t in z.findall("TXS")],
        "m": [{k.lower(): m.get(k) for k in ("NM", "T", "SMI", "SMO")} for m in z.findall("M")],
        "io": [{k.lower(): x.get(k) for k in ("NM", "SMI", "SMO")} for x in z.findall("IO")],
        "nc": ({"ni": z.find("NC").get("NI"), "no": z.find("NC").get("NO")}
               if z.find("NC") is not None else None),
        "epz": ({k.lower(): z.find("EPZ").get(k) for k in ("EPC", "EPCS", "EPSM")}
                if z.find("EPZ") is not None else None),
    }


def register_config(conn) -> tuple[dict, dict[str, int]]:
    taxes = [
        {"tx_num": int(i), "letter": str(n), "txpr": float(str(p).replace(",", ".")),
         "dtpr": float(str(x).replace(",", "."))}
        for i, n, x, p in conn.execute("SELECT ID, NAME, EXCISE, TAXPRC FROM TAXES ORDER BY ID")
    ]
    forms = [
        {"pay_index": int(i), "name": str(n), "iscash": int(c) == 1}
        for i, n, c in conn.execute("SELECT ID, NAME, ISCASH FROM PayForms ORDER BY ID")
    ]
    return {"tax_groups": taxes, "payment_forms": forms}, {f["name"]: f["pay_index"] for f in forms}


def main(argv: list[str]) -> int:
    ap = argparse.ArgumentParser()
    ap.add_argument("--rank", type=int, required=True)
    ap.add_argument("--dry-run", action="store_true",
                    help="reconstruct and count, write nothing (survey of other registers)")
    args = ap.parse_args(argv)
    path = next(p for r, p, _ in ranked() if r == args.rank)
    if args.dry_run:
        out_path = Path(os.devnull)
    else:
        out_dir = OUT_ROOT / f"rank{args.rank}"
        out_dir.mkdir(parents=True, exist_ok=True)
        os.chmod(OUT_ROOT, 0o700)
        os.chmod(out_dir, 0o700)
        out_path = out_dir / "commands.jsonl"
    started = time.monotonic()
    conn = open_ro(path)
    counts: Counter = Counter()
    notes_c: Counter = Counter()
    shift_ord = 0
    shift_of: dict = {}
    try:
        config, forms_by_name = register_config(conn)
        fd = os.open(out_path, os.O_WRONLY | os.O_CREAT | os.O_TRUNC, 0o600)
        with os.fdopen(fd, "w", encoding="utf-8") as out:
            out.write(json.dumps({"register": config}, ensure_ascii=False) + "\n")
            rows = conn.execute(
                "SELECT ID, DocType, shiftid, offline, checkxml FROM ksef ORDER BY ID"
            )
            for seq, (kid, doctype, shiftid, offline, xml) in enumerate(rows, start=1):
                rec: dict = {"seq": seq, "doctype": doctype, "offline": offline}
                if doctype == DOC_OPEN:
                    shift_ord += 1
                if shiftid not in shift_of:
                    shift_of[shiftid] = len(shift_of) + 1
                rec["shift"] = shift_of[shiftid]
                root = parse(xml or "")
                try:
                    if root is None:
                        raise NotReconstructible("XML_UNPARSED")
                    dat = root.find("DAT")
                    chk = dat.find("C") if dat is not None else None
                    if doctype == DOC_OPEN:
                        rec["kind"] = "SHIFT_OPEN"
                        rec["command"] = envelope(seq, "SHIFT_OPEN", empty_payload())
                    elif doctype in (DOC_SELL, DOC_RETURN):
                        is_return = doctype == DOC_RETURN
                        rec["kind"] = "RETURN" if is_return else "SELL"
                        if chk is None or chk.get("T") != ("1" if is_return else "0"):
                            raise NotReconstructible("CHECK_TYPE_UNEXPECTED")
                        payload, wc, notes = receipt(chk, is_return, forms_by_name)
                        rec["command"] = envelope(seq, rec["kind"], payload)
                        rec["webcheck"] = wc
                        rec["notes"] = notes
                        for n in notes:
                            notes_c[n] += 1
                    elif doctype in (DOC_SERVICE_IN, DOC_SERVICE):  # C T=2 with I or O
                        o, i = chk.find("O"), chk.find("I")
                        if o is not None and i is None:
                            rec["kind"] = "SERVICE_OUT"
                            amount = xk(o.get("SM"), "O.SM")
                            totals = {"sale_kopecks": 0, "return_kopecks": amount}
                        elif i is not None and o is None:
                            rec["kind"] = "SERVICE_IN"
                            amount = xk(i.get("SM"), "I.SM")
                            totals = {"sale_kopecks": amount, "return_kopecks": 0}
                        else:
                            rec["kind"] = "SERVICE"
                            raise NotReconstructible("SERVICE_SHAPE_UNEXPECTED")
                        rec["command"] = envelope(
                            seq, rec["kind"], {"direction": "SALE", "totals": totals})
                        rec["webcheck"] = {"total": amount}
                    elif doctype == DOC_Z:
                        rec["kind"] = "Z_REPORT"
                        z = dat.find("Z")
                        if z is None:
                            raise NotReconstructible("Z_SHAPE_UNEXPECTED")
                        rec["command"] = envelope(seq, "Z_REPORT", empty_payload())
                        rec["webcheck"] = z_result(z)
                    elif doctype in (DOC_OFFLINE_BEGIN, DOC_OFFLINE_END, DOC_CODES):
                        rec["kind"] = "MODE_DOC"
                        rec["skip"] = "MODE_DOC_BY_DESIGN"  # the gateway decides its mode
                    else:
                        rec["kind"] = "UNKNOWN"
                        raise NotReconstructible("DOCTYPE_UNKNOWN")
                except NotReconstructible as e:
                    rec["skip"] = e.reason
                    rec.pop("command", None)
                except BadNumber as e:
                    rec["skip"] = f"BAD_NUMBER:{e.what}"
                    rec.pop("command", None)
                counts[(rec.get("kind"), rec.get("skip") or "OK")] += 1
                out.write(json.dumps(rec, ensure_ascii=False) + "\n")
    finally:
        conn.close()
    elapsed = time.monotonic() - started
    total = sum(counts.values())
    print(f"rank={args.rank} docs={total} shifts_opened={shift_ord} elapsed={elapsed:.1f}s")
    for (kind, skip), n in sorted(counts.items(), key=lambda kv: (str(kv[0][0]), kv[0][1])):
        print(f"{n:8d}  {kind:12s} {skip}")
    for note, n in sorted(notes_c.items()):
        print(f"{n:8d}  note {note}")
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
