#!/usr/bin/env python3
"""Generate the tee's forwarding methods from the list of the interface's methods.

    python3 windows/webcheck-tee/tools/generate_forwarders.py            # rewrite
    python3 windows/webcheck-tee/tools/generate_forwarders.py --check    # exit 1 if stale

Input : tools/classfiscal_methods.txt   one line per public method of the COM interface
Output: src/ClassFiscalTee.Forwarders.g.cs   one forwarding method per public method
        tests/FakeWebCheck.g.cs              a stand-in "real WebCheck" with the same methods,
                                             used by the tests to prove each call arrives intact
"""
import pathlib
import re
import sys

ROOT = pathlib.Path(__file__).resolve().parents[3]
SOURCE = ROOT / "windows/webcheck-tee/tools/classfiscal_methods.txt"
TEE = ROOT / "windows/webcheck-tee/src/ClassFiscalTee.Forwarders.g.cs"
FAKE = ROOT / "windows/webcheck-tee/tests/FakeWebCheck.g.cs"

HEADER = (
    "// GENERATED from windows/webcheck-tee/tools/classfiscal_methods.txt by\n"
    "// windows/webcheck-tee/tools/generate_forwarders.py. Do not edit by hand.\n"
)


def signatures():
    out = []
    for number, line in enumerate(SOURCE.read_text(encoding="utf-8").splitlines(), start=1):
        line = line.strip()
        if not line or line.startswith("#"):
            continue
        # Every line must be recognised: a method this pattern skipped would be missing from
        # the tee, and 1C's call to it would fail where the real object's would not.
        m = re.fullmatch(r"(bool|string|object) ([A-Za-z_]+)\(([^)]*)\)", line)
        if not m:
            sys.exit(f"generator: {SOURCE.name}:{number}: not a method line: {line!r}")
        ret, name, params = m.groups()
        decl, names = [], []
        for p in (x.strip() for x in params.split(",") if x.strip()):
            pm = re.fullmatch(r'string ([A-Za-z_]+)( = "")?', p)
            if not pm:
                sys.exit(f"generator: unsupported parameter {p!r} in {name}")
            names.append(pm.group(1))
            decl.append(f"string {pm.group(1)}" + (' = ""' if pm.group(2) else ""))
        out.append((ret, name, decl, names))
    if len({name for _, name, _, _ in out}) != len(out):
        sys.exit("generator: a method is listed twice")
    return out


def tee(sigs):
    body = []
    for ret, name, decl, names in sigs:
        args = "".join(", " + a for a in names)
        rtype = {"bool": "bool", "string": "string"}.get(ret, "object")
        cast = f"({rtype})" if rtype != "object" else ""
        body.append(
            f"        public {rtype} {name}({', '.join(decl)})\n"
            "        {\n"
            f'            return {cast}Call("{name}"{args});\n'
            "        }\n"
        )
    return (
        HEADER
        + "//\n// One forwarding method per public method of WebCheck.ClassFiscal: same name, same\n"
        "// parameters, same defaults.\n\n"
        "namespace PrroWebCheckTee\n{\n    public partial class ClassFiscalTee\n    {\n"
        + "\n".join(body)
        + "    }\n}\n"
    )


def fake(sigs):
    body = []
    for ret, name, decl, names in sigs:
        rtype = {"bool": "bool", "string": "string"}.get(ret, "object")
        cast = f"({rtype})" if rtype != "object" else ""
        body.append(
            f"    public {rtype} {name}({', '.join(decl)})\n"
            "    {\n"
            f'        return {cast}Answer("{name}", new string[] {{ {", ".join(names)} }});\n'
            "    }\n"
        )
    return (
        HEADER
        + "//\n// A stand-in for the real WebCheck object: the same public methods; each records the call\n"
        "// and returns what the test told it to.\n\n"
        "public partial class FakeWebCheck\n{\n" + "\n".join(body) + "}\n"
    )


def main():
    sigs = signatures()
    wanted = {TEE: tee(sigs), FAKE: fake(sigs)}
    if "--check" in sys.argv[1:]:
        stale = [str(p.relative_to(ROOT)) for p, text in wanted.items()
                 if not p.exists() or p.read_text(encoding="utf-8") != text]
        if stale:
            sys.exit("stale generated file(s): " + ", ".join(stale))
        print(f"up to date ({len(sigs)} methods)")
        return
    for p, text in wanted.items():
        p.write_text(text, encoding="utf-8", newline="\n")
    print(f"generated {len(sigs)} methods")


if __name__ == "__main__":
    main()
