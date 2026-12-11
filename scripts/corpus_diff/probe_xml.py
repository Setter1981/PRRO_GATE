#!/usr/bin/env python3
"""Shape-only probe of the XML WebCheck sent (`ksef.checkxml`) — corpus differential, slice 1.

PRIVACY: prints element PATHS, attribute NAMES and counts per `ksef.DocType`; for a short
whitelist of PROTOCOL enumerations (check type, payment type code, tax group number, doc
subtype…) it prints the value distribution. Never a name, a sum, a number of a document,
a fiscal number, a timestamp or any text content.

  python3 -I scripts/corpus_diff/probe_xml.py --rank 1
"""
from __future__ import annotations

import argparse
import re
import sqlite3
import sys
import xml.etree.ElementTree as ET
from collections import Counter, defaultdict
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
from probe_schema import open_ro, ranked  # noqa: E402

# (element, attribute) pairs whose VALUES are protocol enumerations, safe to print.
ENUM_ATTRS = {
    ("C", "T"), ("M", "T"), ("P", "TX"), ("P", "TX1"), ("TX", "TX"), ("TX", "TXTY"),
    ("TX", "TXAL"), ("TXS", "TX"), ("TXS", "TXTY"), ("D", "TY"), ("D", "TR"), ("S", "TY"),
    ("S", "TR"), ("RQ", "V"), ("RQ", "PrV"), ("RQ", "NDv"), ("M", "PF"),
    ("C", "RT"), ("E", "VD"), ("IO", "T"),
}
# Element TEXT that is a protocol enumeration.
ENUM_TEXT = {"DOCTYPE", "DOCSUBTYPE", "OFFLINE", "REVOKELASTONLINEDOC", "V"}

DECL = re.compile(r"^\s*<\?xml[^>]*\?>")


def parse(text: str) -> ET.Element | None:
    try:
        return ET.fromstring(DECL.sub("", text, count=1))
    except ET.ParseError:
        return None


def walk(el: ET.Element, prefix: str, out: Counter, enums: Counter) -> None:
    path = f"{prefix}/{el.tag}"
    out[path] += 1
    for name, value in el.attrib.items():
        out[f"{path}@{name}"] += 1
        if (el.tag, name) in ENUM_ATTRS:
            enums[f"{el.tag}@{name}={value}"] += 1
    if el.tag in ENUM_TEXT and el.text is not None and len(el.text.strip()) <= 3:
        enums[f"{el.tag}#text={el.text.strip()}"] += 1
    for child in el:
        walk(child, path, out, enums)


# Numeric attributes whose value SHAPE (digits → D, e.g. "D.D") is printed with --shapes.
SHAPE_ATTRS = {
    "P": ["SM", "PRC", "Q"], "D": ["SM"], "S": ["SM"], "M": ["SM", "RM"], "E": ["SM", "CS"],
    "TX": ["TXSM", "DTSM", "TXPR", "DTPR"], "O": ["SM"], "I": ["SM"],
    "TXS": ["SMI", "SMO", "TXI", "TXO", "DTI", "DTO", "TXPR", "DTPR", "wchkain", "wchkaout",
            "N", "TS"],
    "IO": ["SMI", "SMO"], "NC": ["NI", "NO"], "EPZ": ["EPC", "EPCS", "EPSM"],
}


def shape(value: str | None) -> str:
    if value is None:
        return "<absent>"
    return re.sub(r"\d+", "D", value)[:12]


def shapes(conn: sqlite3.Connection) -> None:
    c: Counter = Counter()
    for doctype, text in conn.execute("SELECT DocType, checkxml FROM ksef"):
        root = parse(text or "")
        if root is None:
            continue
        for el in root.iter():
            for name in SHAPE_ATTRS.get(el.tag, []):
                c[(doctype, el.tag, name, shape(el.get(name)))] += 1
    for key in sorted(c, key=str):
        print(f"{c[key]:8d}  DocType={key[0]} {key[1]}@{key[2]} shape={key[3]}")


def main(argv: list[str]) -> int:
    parser = argparse.ArgumentParser()
    parser.add_argument("--rank", type=int, required=True)
    parser.add_argument("--column", default="checkxml", choices=["checkxml", "checksigned"])
    parser.add_argument("--shapes", action="store_true")
    args = parser.parse_args(argv)
    path = next(p for r, p, _ in ranked() if r == args.rank)
    conn = open_ro(path)
    if args.shapes:
        shapes(conn)
        return 0
    paths: dict[int, Counter] = defaultdict(Counter)
    enums: dict[int, Counter] = defaultdict(Counter)
    docs: Counter = Counter()
    unparsed: Counter = Counter()
    offline: Counter = Counter()
    try:
        for doctype, text, off in conn.execute(
            f"SELECT DocType, {args.column}, offline FROM ksef ORDER BY ID"
        ):
            docs[doctype] += 1
            offline[(doctype, off)] += 1
            root = parse(text or "")
            if root is None:
                unparsed[doctype] += 1
                continue
            walk(root, "", paths[doctype], enums[doctype])
    finally:
        conn.close()
    for doctype in sorted(docs):
        print(f"== DocType={doctype}: docs={docs[doctype]} unparsed={unparsed[doctype]} "
              f"offline={ {k[1]: v for k, v in offline.items() if k[0] == doctype} }")
        for p, n in sorted(paths[doctype].items()):
            print(f"   {n:7d} {p}")
        for e, n in sorted(enums[doctype].items()):
            print(f"   enum {n:7d} {e}")
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
