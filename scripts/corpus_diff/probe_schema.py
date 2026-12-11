#!/usr/bin/env python3
"""Schema-only probe of the WebCheck production dumps (corpus differential, slice 1).

PRIVACY: the dumps are REAL receipts. This probe prints ONLY:
  * a register's RANK (by CHECKHEAD row count) — never its file name (the file name IS the
    fiscal number);
  * table / column names, declared types, row counts, NULL-rates, distinct-value COUNTS,
    min/max text LENGTHS.
It never prints a value of any column. It never touches the OPERATORS table at all.

  python3 -I scripts/corpus_diff/probe_schema.py rank            # registers ranked by receipts
  python3 -I scripts/corpus_diff/probe_schema.py schema --rank 1 # schema stats of rank 1
"""
from __future__ import annotations

import argparse
import sqlite3
import sys
from pathlib import Path

DUMPS = Path.home() / "webcheck_dumps"
# Never opened, never named in a query: holds an obfuscated key password.
FORBIDDEN_TABLES = {"operators"}


def open_ro(path: Path) -> sqlite3.Connection:
    return sqlite3.connect(f"file:{path}?mode=ro", uri=True)


def tables(conn: sqlite3.Connection) -> list[str]:
    rows = conn.execute("SELECT name FROM sqlite_master WHERE type='table' ORDER BY name").fetchall()
    return [r[0] for r in rows]


def count(conn: sqlite3.Connection, table: str) -> int:
    if table not in tables(conn):
        return -1
    return conn.execute(f'SELECT COUNT(*) FROM "{table}"').fetchone()[0]


def ranked() -> list[tuple[int, Path, dict[str, int]]]:
    out = []
    for path in sorted(DUMPS.glob("*.db")):
        conn = open_ro(path)
        try:
            counts = {t: count(conn, t) for t in ("CHECKHEAD", "ksef", "SHIFTS")}
        finally:
            conn.close()
        out.append((counts["CHECKHEAD"], path, counts))
    out.sort(key=lambda item: (-item[0], item[1].name))
    return [(i + 1, p, c) for i, (_, p, c) in enumerate(out)]


def suffix_shape(path: Path) -> str:
    stem = path.stem
    tail = stem.split("_", 1)[1] if "_" in stem else ""
    return tail if tail.isalpha() else ("<non-alpha>" if tail else "")


def cmd_rank() -> None:
    for rank, path, counts in ranked():
        print(f"rank={rank:2d} suffix={suffix_shape(path) or '-':6s} "
              + " ".join(f"{k}={v}" for k, v in counts.items()))


def cmd_schema(rank: int, only: list[str] | None) -> None:
    path = next(p for r, p, _ in ranked() if r == rank)
    conn = open_ro(path)
    try:
        for table in tables(conn):
            if table.lower() in FORBIDDEN_TABLES:
                print(f"== {table}: (not probed — forbidden table)")
                continue
            if only and table not in only:
                continue
            n = count(conn, table)
            print(f"== {table}: rows={n}")
            for cid, name, ctype, *_ in conn.execute(f'PRAGMA table_info("{table}")'):
                if n == 0:
                    print(f"   {name:24s} {ctype:12s}")
                    continue
                nulls, distinct, lmin, lmax = conn.execute(
                    f'SELECT SUM("{name}" IS NULL), COUNT(DISTINCT "{name}"), '
                    f'MIN(LENGTH("{name}")), MAX(LENGTH("{name}")) FROM "{table}"'
                ).fetchone()
                print(f"   {name:24s} {ctype:12s} null={nulls / n:6.1%} distinct={distinct:<7d} "
                      f"len={lmin}..{lmax}")
    finally:
        conn.close()


def cmd_shapes(rank: int, table: str, columns: list[str]) -> None:
    """typeof() and digit-masked SHAPE ("D,D", "D.D") distribution of numeric columns."""
    import re
    from collections import Counter

    if table.lower() in FORBIDDEN_TABLES:
        raise SystemExit("forbidden table")
    path = next(p for r, p, _ in ranked() if r == rank)
    conn = open_ro(path)
    try:
        for col in columns:
            c: Counter = Counter()
            for kind, value in conn.execute(f'SELECT typeof("{col}"), "{col}" FROM "{table}"'):
                text = "" if value is None else str(value)
                c[(kind, re.sub(r"\d+", "D", text)[:10])] += 1
            for (kind, shp), n in sorted(c.items()):
                print(f"{n:8d}  {table}.{col} typeof={kind} shape={shp}")
    finally:
        conn.close()


def main(argv: list[str]) -> int:
    parser = argparse.ArgumentParser()
    sub = parser.add_subparsers(dest="cmd", required=True)
    sub.add_parser("rank")
    shp = sub.add_parser("shapes")
    shp.add_argument("--rank", type=int, required=True)
    shp.add_argument("--table", required=True)
    shp.add_argument("--column", action="append", required=True)
    schema = sub.add_parser("schema")
    schema.add_argument("--rank", type=int, required=True)
    schema.add_argument("--table", action="append")
    args = parser.parse_args(argv)
    if args.cmd == "rank":
        cmd_rank()
    elif args.cmd == "shapes":
        cmd_shapes(args.rank, args.table, args.column)
    else:
        cmd_schema(args.rank, args.table)
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
