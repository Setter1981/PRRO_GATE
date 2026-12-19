#!/usr/bin/env python3
"""Generate the tee's forwarding methods from the lists of the interfaces' methods.

    python3 windows/webcheck-tee/tools/generate_forwarders.py            # rewrite
    python3 windows/webcheck-tee/tools/generate_forwarders.py --check    # exit 1 if stale

Input : tools/classfiscal_methods.txt          one line per public method of WebCheck.ClassFiscal
Output: src/ClassFiscalTee.Forwarders.g.cs     one forwarding method per public method
        tests/FakeWebCheck.g.cs                a stand-in "real WebCheck" with the same methods,
                                               used by the tests to prove each call arrives intact

Input : tools/classfiscalserver_methods.txt    the same for WebCheckServer.ClassFiscal
Output: src/ClassFiscalServerTee.Forwarders.g.cs
        tests/FakeWebCheckServer.g.cs

A parameter is `string <name>`, `string <name> = ""` (optional) or `ref string <name>` (the
method hands a result back through it).
"""
import pathlib
import re
import sys

ROOT = pathlib.Path(__file__).resolve().parents[3]
TOOLS = "windows/webcheck-tee/tools/"


class Interface:
    def __init__(self, source, tee, fake, tee_class, fake_class, tee_about, fake_about):
        self.source = ROOT / (TOOLS + source)
        self.source_name = TOOLS + source
        self.tee = ROOT / ("windows/webcheck-tee/" + tee)
        self.fake = ROOT / ("windows/webcheck-tee/" + fake)
        self.tee_class = tee_class
        self.fake_class = fake_class
        self.tee_about = tee_about
        self.fake_about = fake_about


INTERFACES = [
    Interface(
        "classfiscal_methods.txt",
        "src/ClassFiscalTee.Forwarders.g.cs",
        "tests/FakeWebCheck.g.cs",
        "ClassFiscalTee",
        "FakeWebCheck",
        "// One forwarding method per public method of WebCheck.ClassFiscal: same name, same\n"
        "// parameters, same defaults.\n",
        "// A stand-in for the real WebCheck object: the same public methods; each records the call\n"
        "// and returns what the test told it to.\n",
    ),
    Interface(
        "classfiscalserver_methods.txt",
        "src/ClassFiscalServerTee.Forwarders.g.cs",
        "tests/FakeWebCheckServer.g.cs",
        "ClassFiscalServerTee",
        "FakeWebCheckServer",
        "// One forwarding method per public method of WebCheckServer.ClassFiscal: same name, same\n"
        "// parameters; a `ref` parameter gets back what the real object left in it.\n",
        "// A stand-in for the real WebCheckServer.ClassFiscal object: the same public methods; each\n"
        "// records the call, sets a `ref` parameter and returns what the test told it to.\n",
    ),
]


def header(interface):
    return (
        f"// GENERATED from {interface.source_name} by\n"
        "// windows/webcheck-tee/tools/generate_forwarders.py. Do not edit by hand.\n"
    )


def signatures(interface):
    source = interface.source
    out = []
    for number, line in enumerate(source.read_text(encoding="utf-8").splitlines(), start=1):
        line = line.strip()
        if not line or line.startswith("#"):
            continue
        # Every line must be recognised: a method this pattern skipped would be missing from
        # the tee, and 1C's call to it would fail where the real object's would not.
        m = re.fullmatch(r"(bool|string|object) ([A-Za-z_]+)\(([^)]*)\)", line)
        if not m:
            sys.exit(f"generator: {source.name}:{number}: not a method line: {line!r}")
        ret, name, params = m.groups()
        decl, names, by_ref = [], [], []
        for p in (x.strip() for x in params.split(",") if x.strip()):
            pm = re.fullmatch(r'(ref )?string ([A-Za-z_]+)( = "")?', p)
            if not pm or (pm.group(1) and pm.group(3)):
                sys.exit(f"generator: unsupported parameter {p!r} in {name}")
            if pm.group(1):
                by_ref.append(len(names))
            names.append(pm.group(2))
            decl.append(("ref " if pm.group(1) else "") + f"string {pm.group(2)}"
                        + (' = ""' if pm.group(3) else ""))
        out.append((ret, name, decl, names, by_ref))
    if len({sig[1] for sig in out}) != len(out):
        sys.exit(f"generator: {source.name}: a method is listed twice")
    return out


def rtype_of(ret):
    return {"bool": "bool", "string": "string"}.get(ret, "object")


def tee(interface, sigs):
    body = []
    for ret, name, decl, names, by_ref in sigs:
        rtype = rtype_of(ret)
        cast = f"({rtype})" if rtype != "object" else ""
        if not by_ref:
            args = "".join(", " + a for a in names)
            body.append(
                f"        public {rtype} {name}({', '.join(decl)})\n"
                "        {\n"
                f'            return {cast}Call("{name}"{args});\n'
                "        }\n"
            )
            continue
        positions = "".join(f", {i}" for i in by_ref)
        back = "".join(f"            {names[i]} = arguments[{i}];\n" for i in by_ref)
        body.append(
            f"        public {rtype} {name}({', '.join(decl)})\n"
            "        {\n"
            f"            string[] arguments = {{ {', '.join(names)} }};\n"
            f'            object result = CallByRef("{name}", arguments{positions});\n'
            + back
            + f"            return {cast}result;\n"
            "        }\n"
        )
    return (
        header(interface)
        + "//\n" + interface.tee_about + "\n"
        f"namespace PrroWebCheckTee\n{{\n    public partial class {interface.tee_class}\n    {{\n"
        + "\n".join(body)
        + "    }\n}\n"
    )


def fake(interface, sigs):
    body = []
    for ret, name, decl, names, by_ref in sigs:
        rtype = rtype_of(ret)
        cast = f"({rtype})" if rtype != "object" else ""
        if not by_ref:
            body.append(
                f"    public {rtype} {name}({', '.join(decl)})\n"
                "    {\n"
                f'        return {cast}Answer("{name}", new string[] {{ {", ".join(names)} }});\n'
                "    }\n"
            )
            continue
        # The `ref` parameter is set BEFORE the answer, so a stand-in told to throw has set it
        # all the same — as a real method that fails half-way may have.
        sets = "".join(
            f'        {names[i]} = Output("{name}", "{names[i]}", {names[i]});\n' for i in by_ref
        )
        body.append(
            f"    public {rtype} {name}({', '.join(decl)})\n"
            "    {\n"
            f"        string[] arguments = {{ {', '.join(names)} }};\n"
            + sets
            + f'        return {cast}Answer("{name}", arguments);\n'
            "    }\n"
        )
    return (
        header(interface)
        + "//\n" + interface.fake_about + "\n"
        f"public partial class {interface.fake_class}\n{{\n" + "\n".join(body) + "}\n"
    )


def main():
    wanted = {}
    counts = []
    for interface in INTERFACES:
        sigs = signatures(interface)
        wanted[interface.tee] = tee(interface, sigs)
        wanted[interface.fake] = fake(interface, sigs)
        counts.append(f"{interface.source.name}: {len(sigs)} methods")
    if "--check" in sys.argv[1:]:
        stale = [str(p.relative_to(ROOT)) for p, text in wanted.items()
                 if not p.exists() or p.read_text(encoding="utf-8") != text]
        if stale:
            sys.exit("stale generated file(s): " + ", ".join(stale))
        print("up to date (" + "; ".join(counts) + ")")
        return
    for p, text in wanted.items():
        p.write_text(text, encoding="utf-8", newline="\n")
    print("generated (" + "; ".join(counts) + ")")


if __name__ == "__main__":
    main()
