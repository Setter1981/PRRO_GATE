#!/usr/bin/env python3
"""Generate the tee's forwarding methods from WebCheck's decompiled API class.

    python3 windows/webcheck-tee/tools/generate_forwarders.py            # rewrite
    python3 windows/webcheck-tee/tools/generate_forwarders.py --check    # exit 1 if stale

Input : docs/webcheck_reverse_v2/WebCheck/ClassFiscal.cs (WebCheck 6.0.8, decompiled)
Output: src/ClassFiscalTee.Forwarders.g.cs   one forwarding method per public method
        tests/FakeWebCheck.g.cs              a stand-in "real WebCheck" with the same methods,
                                             used by the tests to prove each call arrives intact
"""
import pathlib
import re
import sys

ROOT = pathlib.Path(__file__).resolve().parents[3]
SOURCE = ROOT / "docs/webcheck_reverse_v2/WebCheck/ClassFiscal.cs"
TEE = ROOT / "windows/webcheck-tee/src/ClassFiscalTee.Forwarders.g.cs"
FAKE = ROOT / "windows/webcheck-tee/tests/FakeWebCheck.g.cs"

HEADER = (
    "// GENERATED from docs/webcheck_reverse_v2/WebCheck/ClassFiscal.cs (WebCheck 6.0.8) by\n"
    "// windows/webcheck-tee/tools/generate_forwarders.py. Do not edit by hand.\n"
)


def signatures():
    src = SOURCE.read_text(encoding="utf-8")
    found = re.findall(r"^\tpublic (bool|string|TypErrStrUpdate) ([A-Za-z_]+)\(([^)]*)\)", src, re.M)
    # Every public method must be recognised: a method this pattern skipped would be missing
    # from the tee, and 1C's call to it would fail where WebCheck's own would not.
    every = re.findall(r"^\tpublic (?!ClassFiscal\()[\w<>\[\]]+ [A-Za-z_]+\(", src, re.M)
    if len(found) != len(every):
        sys.exit(f"generator: {len(every)} public methods in the source, {len(found)} recognised")
    out = []
    for ret, name, params in found:
        decl, names = [], []
        for p in (x.strip() for x in params.split(",") if x.strip()):
            m = re.fullmatch(r'string ([A-Za-z_]+)( = "")?', p)
            if not m:
                sys.exit(f"generator: unsupported parameter {p!r} in {name}")
            names.append(m.group(1))
            decl.append(f"string {m.group(1)}" + (' = ""' if m.group(2) else ""))
        out.append((ret, name, decl, names))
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
