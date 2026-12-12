#!/usr/bin/env python3
"""DEBUG — print one document in full: WebCheck's XML (by the reader's `seq`), the reader's
record, and the gateway's answer + XML from the runner's output.

PRINTS REAL CONTENT (goods, sums, numbers). For local debugging of the reader / comparator
only; never paste its output into the repository.

  python3 -I scripts/corpus_diff/show_doc.py --rank 1 --seq 3758
"""
from __future__ import annotations

import argparse
import json
import sys
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
from probe_schema import open_ro, ranked  # noqa: E402

ROOT = Path("/home/setter/mutation-runs/corpus-diff")


def main(argv: list[str]) -> int:
    ap = argparse.ArgumentParser()
    ap.add_argument("--rank", type=int, required=True)
    ap.add_argument("--seq", type=int, action="append", required=True)
    args = ap.parse_args(argv)
    path = next(p for r, p, _ in ranked() if r == args.rank)
    d = ROOT / f"rank{args.rank}"
    wanted = set(args.seq)
    conn = open_ro(path)
    rows = conn.execute("SELECT DocType, offline, checkxml FROM ksef ORDER BY ID")
    for seq, (doctype, offline, xml) in enumerate(rows, start=1):
        if seq in wanted:
            print(f"=== seq {seq} DocType={doctype} offline={offline}\n--- WebCheck XML\n{xml}")
    conn.close()
    for name in ("commands.jsonl", "ours.jsonl"):
        p = d / name
        if not p.exists():
            continue
        with open(p, encoding="utf-8") as f:
            for line in f:
                if not line.endswith("\n"):
                    break  # the runner is still writing this line
                rec = json.loads(line)
                if rec.get("seq") in wanted:
                    xml = rec.pop("xml", None)
                    print(f"--- {name} seq {rec['seq']}\n{json.dumps(rec, ensure_ascii=False)}")
                    if xml:
                        print("--- our XML\n" + xml.encode("latin-1").decode("cp1251"))
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
