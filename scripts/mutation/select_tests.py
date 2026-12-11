#!/usr/bin/env python3
"""Per-mutant TEST SELECTION for the mutation diff-gate (bd PRRO_GATE-a0d).

The gate's cost is (mutants) x (rebuild + the WHOLE `prro` suite, ~270 test binaries). Most of
those binaries cannot execute a given mutated function at all, so for them the run is pure
cost. This script answers, per mutant: which test targets CAN execute the mutated code? The
gate runs only those (plus the lib and bin unit tests, always) — and run.sh then re-runs, on
the FULL suite, every mutant the selection did not kill. So the selection can change how long
the gate takes; it cannot change the verdict (see "WHAT IT DOES NOT HAVE TO GET RIGHT").

THE RULE — static reverse reachability over ITEMS, over-approximating on purpose:

  Items (nodes) of a library file: every module-scope fn / struct / enum / union / trait /
  type / const / static / macro_rules!, every `use … as ALIAS`, and every name a module-level
  macro call generates (`db_text_enum!(DbDocState, …)`). The code of an `impl` block belongs
  to the items its header names (`impl Tr for T` -> T and Tr): a method or trait-impl body
  only runs on a value of T or through Tr. Nested fns and closures belong to their item.

  An item A may ENTER an item B when A's tokens (signature + body, string literals included:
  serde's `with = "path"`) mention B's name AND A's file can name B's module: it writes a path
  through it (`b_mod::x`, `use …::b_mod::…`) or through a `pub use` re-exporter of it, or it is
  B's own file / a descendant module (`self`, `super`, `use super::*`). Macros need no path.

  R(mutant) = the item(s) enclosing the mutated line, plus every item that may enter an item
  already in R, to a fixpoint. Select(mutant) = `--lib --bins`, plus every integration-test
  target whose sources (file, `mod`/`#[path]` modules, `include!`, trybuild fixtures) mention
  an item of R with the same path rule, plus
    * every target that spawns the binary (`CARGO_BIN_EXE_`) when R reaches `main.rs`;
    * every target that reads the SOURCE TEXT of the mutated file (names its path / file
      name) or walks the source tree (`read_dir`/`WalkDir` and a `"src"` literal): a mutation
      changes the text such tests assert on.

WHY IT IS A SUPERSET (the argument a reviewer should attack): mutated code runs only if its
item is entered. A free fn / const / static is entered only by naming it, through its module's
path. A method / trait impl runs only on a value of a type its impl header names, or through a
trait it names; such a value is created only where the type is named, or flows out of an item
that names it (a signature, a field, a constructor) — and that item is in R by the same rule,
transitively, up to whatever the test names. `#[cfg(test)] mod … {}` blocks are skipped: they
are not in the library the integration tests link (`--lib` always runs and covers them).

WHAT IT DOES NOT HAVE TO GET RIGHT: run.sh re-runs every mutant the selected tests did NOT
kill (missed or timed out) against the FULL suite, and reports each one the full suite then
kills as a `selection gap`. A selection that is too small costs time; it cannot produce a
false survivor or hide one. A mutated line the analysis cannot place falls back to the FULL
suite, as does any analysis error.

Usage:
  select_tests.py groups  --crate rust/prro --mutants LIST --out DIR
  select_tests.py targets --crate rust/prro MUTANT_OR_FILE...
  select_tests.py table   --crate rust/prro --mutants LIST [--times NEXTEST_LOG]
"""

import argparse
import bisect
import os
import re
import sys
from collections import defaultdict

IDENT_RE = re.compile(r"[A-Za-z_][A-Za-z0-9_]*")
KEYWORDS = set(
    "as async await break const continue crate dyn else enum extern false fn for if impl in "
    "let loop match mod move mut pub ref return self Self static struct super trait true type "
    "union unsafe use where while abstract become box do final macro override priv typeof "
    "unsized virtual yield try gen".split()
)
DEF_KEYWORDS = {"fn", "struct", "enum", "union", "trait", "type", "const", "static"}
BIN_TOKEN = "__PRRO_BIN__"
RAW_STR_RE = re.compile(r'(?:b|c)?r(#*)"')
CHAR_RE = re.compile(r"(\\u\{[0-9a-fA-F_]+\}|\\x[0-9a-fA-F]{2}|\\.|[^\\'\n])'")
NUM_RE = re.compile(r"[0-9][0-9A-Za-z_]*")


# ── lexing ──────────────────────────────────────────────────────────────────────────────
class Tok:
    __slots__ = ("kind", "text", "line")

    def __init__(self, kind, text, line):
        self.kind = kind  # 'id' | 'p' (punct) | 's' (string literal body) | 'lt'
        self.text = text
        self.line = line


def lex(src):
    """A small Rust lexer: drops comments, keeps identifiers, punctuation and string bodies."""
    starts = [0] + [m.end() for m in re.finditer("\n", src)]
    toks = []
    i, n = 0, len(src)

    def add(kind, text, pos):
        toks.append(Tok(kind, text, bisect.bisect_right(starts, pos)))

    while i < n:
        c = src[i]
        if c.isspace():
            i += 1
            continue
        if src.startswith("//", i):
            j = src.find("\n", i)
            i = n if j < 0 else j
            continue
        if src.startswith("/*", i):
            depth, i = 1, i + 2
            while i < n and depth:
                if src.startswith("/*", i):
                    depth, i = depth + 1, i + 2
                elif src.startswith("*/", i):
                    depth, i = depth - 1, i + 2
                else:
                    i += 1
            continue
        m = RAW_STR_RE.match(src, i)
        if m:
            close = '"' + m.group(1)
            j = src.find(close, m.end())
            j = n if j < 0 else j
            add("s", src[m.end():j], i)
            i = j + len(close)
            continue
        if c == '"' or (c in "bc" and i + 1 < n and src[i + 1] == '"'):
            j = i + (1 if c == '"' else 2)
            start = j
            while j < n and src[j] != '"':
                j += 2 if src[j] == "\\" else 1
            add("s", src[start:j], i)
            i = j + 1
            continue
        if c == "'" or (c == "b" and i + 1 < n and src[i + 1] == "'"):
            k = i + (1 if c == "'" else 2)
            m = CHAR_RE.match(src, k)
            if m:  # a char literal
                add("lt", "", i)
                i = m.end()
                continue
            m = IDENT_RE.match(src, k)  # a lifetime / label
            add("lt", m.group(0) if m else "", i)
            i = m.end() if m else k
            continue
        if c.isalpha() or c == "_":
            m = IDENT_RE.match(src, i)
            word, pos = m.group(0), i
            i = m.end()
            if word == "r" and i < n and src[i] == "#":  # raw identifier r#type
                m2 = IDENT_RE.match(src, i + 1)
                if m2:
                    word, i = m2.group(0), m2.end()
            add("id", word, pos)
            continue
        if c.isdigit():
            i = NUM_RE.match(src, i).end()
            continue
        add("p", c, i)
        i += 1
    return toks


def skip_cfg_test_mods(toks):
    """Drop `#[cfg(test)] mod name { ... }` blocks (not compiled into the linked library)."""
    out, i, n = [], 0, len(toks)
    pat = ["#", "[", "cfg", "(", "test", ")", "]"]
    while i < n:
        if [t.text for t in toks[i:i + 7]] == pat:
            j = i + 7
            while j < n and toks[j].kind == "id" and toks[j].text in ("pub", "crate"):
                j += 1
            if j + 2 < n and toks[j].text == "mod" and toks[j + 2].text == "{":
                depth, k = 0, j + 2
                while k < n:
                    if toks[k].kind == "p" and toks[k].text == "{":
                        depth += 1
                    elif toks[k].kind == "p" and toks[k].text == "}":
                        depth -= 1
                        if depth == 0:
                            break
                    k += 1
                i = k + 1
                continue
        out.append(toks[i])
        i += 1
    return out


def bracket_matches(toks):
    match, stack = {}, []
    pairs = {")": "(", "]": "[", "}": "{"}
    for i, t in enumerate(toks):
        if t.kind != "p":
            continue
        if t.text in "([{":
            stack.append(i)
        elif t.text in ")]}":
            while stack and toks[stack[-1]].text != pairs[t.text]:
                stack.pop()  # tolerate an unbalanced token: never crash, stay conservative
            if stack:
                match[stack.pop()] = i
    return match


def ids_in(toks, a, b):
    ids = set()
    for t in toks[a:b]:
        if t.kind == "id":
            ids.add(t.text)
        elif t.kind == "s":
            ids.update(IDENT_RE.findall(t.text))
    return ids


def qualified_refs(toks):
    """(module, name) pairs this code can name: `module::name` written out, or imported by a
    `use` tree (`use a::module::{name, sub::x}` -> (module, name), (sub, x)); plus the modules
    it glob-imports (`use a::module::*`)."""
    pairs, globs, n = set(), set(), len(toks)
    aliases = defaultdict(set)

    def tree(i, last):
        # tree := seg ('::' seg)* ('::' ('{' tree (',' tree)* '}' | '*'))? ('as' id)?
        while i < n:
            t = toks[i]
            if t.kind == "p" and t.text == "{":
                i += 1
                while i < n and toks[i].text != "}":
                    if toks[i].text == ",":
                        i += 1
                        continue
                    i = tree(i, last)
                return i + 1
            if t.kind == "p" and t.text == "*":
                globs.add(last)
                return i + 1
            if t.kind == "p" and t.text == ":":
                i += 1
                continue
            if t.kind != "id":
                return i + 1
            if i + 2 < n and toks[i + 1].text == ":" and toks[i + 2].text == ":":
                last = t.text
                i += 3
                continue
            leaf = last if t.text == "self" else t.text  # `use a::module::{self as m}`
            if t.text != "self":
                pairs.add((last, t.text))
            i += 1
            if i + 1 < n and toks[i].text == "as":
                if toks[i + 1].kind == "id" and toks[i + 1].text != "_":
                    aliases[toks[i + 1].text].add(leaf)  # `use …::audit_log as al` -> al::append
                i += 2
            return i
        return i

    i = 0
    while i < n:
        t = toks[i]
        if t.kind == "id" and t.text == "use" and i + 1 < n and toks[i + 1].kind in ("id", "p"):
            j = tree(i + 1, "")
            i = max(j, i + 1)
            continue
        if (t.kind == "id" and i + 3 < n and toks[i + 1].text == ":" and toks[i + 2].text == ":"
                and toks[i + 3].kind == "id"):
            pairs.add((t.text, toks[i + 3].text))
        i += 1
    # A renamed import stands for what it renames: `al::append` names audit_log's `append`.
    for _ in range(3):  # alias of an alias
        for a, x in list(pairs):
            for target in aliases.get(a, ()):
                pairs.add((target, x))
        for a in list(globs):
            globs.update(aliases.get(a, ()))
    return pairs, globs


# ── item parsing ────────────────────────────────────────────────────────────────────────
class Item:
    """One module-scope item (or impl block) of a file: what it is called, what it mentions."""

    __slots__ = ("names", "header", "macro", "ids", "first", "last", "kind")

    def __init__(self, kind, names, ids, first, last, header=(), macro=False):
        self.kind = kind
        self.names = set(names)      # names it defines (empty for an impl block)
        self.header = list(header)   # impl blocks: identifiers of the header
        self.macro = macro
        self.ids = ids
        self.first = first
        self.last = last


def parse_items(toks):
    """Module-scope items, at any `mod { }` depth, plus `pub use` identifiers."""
    match = bracket_matches(toks)
    items, pub_use_ids, use_ids = [], set(), set()
    n = len(toks)

    def end_of(i, stop_at_brace):
        """Index of the item's last token: its `{…}` body (when allowed) or the `;`."""
        j = i
        while j < n:
            t = toks[j]
            if t.kind == "p" and t.text in "([" and j in match:
                j = match[j] + 1
                continue
            if t.kind == "p" and t.text == "{" and j in match:
                if stop_at_brace:
                    return match[j]
                j = match[j] + 1
                continue
            if t.kind == "p" and t.text in ";}":
                return j
            j += 1
        return n - 1

    def walk(i, end):
        while i < end:
            t = toks[i]
            if t.kind == "p" and t.text == "#":  # attribute: #[…] / #![…]
                k = i + 1
                if k < end and toks[k].text == "!":
                    k += 1
                if k < end and toks[k].text == "[" and k in match:
                    i = match[k] + 1
                    continue
                i += 1
                continue
            if t.kind != "id":
                i += 1
                continue
            w = t.text
            nxt = toks[i + 1] if i + 1 < n else None
            if w == "pub":  # pub / pub(crate) / pub(in path)
                i += 1
                if nxt is not None and nxt.text == "(" and i in match:
                    i = match[i] + 1
                continue
            if w in ("unsafe", "async", "default", "auto"):
                i += 1
                continue
            if w == "extern":
                if nxt is not None and nxt.kind == "s":
                    k = i + 2
                    if k < n and toks[k].text == "{" and k in match:
                        walk(k + 1, match[k])  # foreign items
                        i = match[k] + 1
                        continue
                    i += 2
                    continue
                if nxt is not None and nxt.text == "crate":
                    i = end_of(i, False) + 1
                    continue
                i += 1
                continue
            if w == "mod":
                k = i + 2
                if k < n and toks[k].text == "{" and k in match:
                    walk(k + 1, match[k])
                    i = match[k] + 1
                else:
                    i = k + 1
                continue
            if w == "use":
                public = i and toks[i - 1].text == "pub" or (
                    i and toks[i - 1].text == ")" and "pub" in [x.text for x in toks[max(0, i - 5):i]]
                )
                j = end_of(i, False)
                ids = ids_in(toks, i + 1, j)
                use_ids.update(ids)
                if public:
                    pub_use_ids.update(ids)
                aliases = [
                    toks[k + 1].text for k in range(i, j)
                    if toks[k].text == "as" and toks[k + 1].kind == "id" and toks[k + 1].text != "_"
                ]
                if aliases:
                    items.append(Item("alias", aliases, ids, t.line, toks[j].line))
                i = j + 1
                continue
            if w == "impl":
                k = i + 1
                while k < n and not (toks[k].kind == "p" and toks[k].text in "{;"):
                    k = match[k] + 1 if (toks[k].kind == "p" and toks[k].text in "([" and k in match) else k + 1
                hdr = [x.text for x in toks[i + 1:k] if x.kind == "id" and x.text not in KEYWORDS]
                j = match.get(k, k) if k < n and toks[k].text == "{" else k
                items.append(Item("impl", (), ids_in(toks, i, j + 1), t.line, toks[min(j, n - 1)].line, header=hdr))
                i = j + 1
                continue
            if w in DEF_KEYWORDS:
                k = i + 1
                while k < n and toks[k].kind == "id" and toks[k].text in ("mut", "fn", "unsafe", "async", "extern"):
                    k += 1
                if k < n and toks[k].kind == "s":  # const extern "C" fn
                    k += 1
                    while k < n and toks[k].kind == "id" and toks[k].text == "fn":
                        k += 1
                name = toks[k].text if k < n and toks[k].kind == "id" else None
                stop_at_brace = w in ("fn", "struct", "enum", "union", "trait")
                if w == "const" and k < n and toks[k - 1].text == "fn":
                    stop_at_brace = True
                j = end_of(k, stop_at_brace)
                names = [name] if name and name not in KEYWORDS and name != "_" else []
                items.append(Item(w, names, ids_in(toks, i, j + 1), t.line, toks[j].line))
                i = j + 1
                continue
            if w == "macro_rules" and nxt is not None and nxt.text == "!":
                name = toks[i + 2].text if i + 2 < n and toks[i + 2].kind == "id" else None
                k = i + 3
                j = match.get(k, k) if k < n and toks[k].text in "([{" else k
                if j < n - 1 and toks[j].text != "}" and j + 1 < n and toks[j + 1].text == ";":
                    j += 1
                items.append(Item("macro", [name] if name else [], ids_in(toks, i, j + 1), t.line, toks[min(j, n - 1)].line, macro=True))
                i = j + 1
                continue
            if nxt is not None and nxt.text == "!" and i + 2 < n and toks[i + 2].text in "([{" and (i + 2) in match:
                # A module-level macro call: the names it generates are its top-level
                # arguments or follow a definition keyword inside it; attributes are not.
                k = i + 2
                j = match[k]
                gen, depth, attr_depth = set(), 0, None
                for x in range(k, j + 1):
                    tx = toks[x]
                    if tx.kind == "p" and tx.text in "([{":
                        if tx.text == "[" and toks[x - 1].text == "#" and attr_depth is None:
                            attr_depth = depth
                        depth += 1
                    elif tx.kind == "p" and tx.text in ")]}":
                        depth -= 1
                        if attr_depth is not None and depth == attr_depth:
                            attr_depth = None
                    elif tx.kind == "id" and tx.text not in KEYWORDS and attr_depth is None:
                        after_def = toks[x - 1].kind == "id" and toks[x - 1].text in DEF_KEYWORDS
                        if depth == 1 or after_def:
                            gen.add(tx.text)
                if j + 1 < n and toks[j + 1].text == ";":
                    j += 1
                items.append(Item("macro_call", gen, ids_in(toks, i, j + 1) | {w}, t.line, toks[j].line))
                i = j + 1
                continue
            i += 1

    walk(0, n)
    return items, pub_use_ids, use_ids


# ── the crate model ─────────────────────────────────────────────────────────────────────
class Crate:
    def __init__(self, crate_dir):
        self.crate_dir = os.path.normpath(crate_dir)
        self.ws_prefix = os.path.basename(self.crate_dir)  # "prro"
        self.src = os.path.join(self.crate_dir, "src")
        self.tests_dir = os.path.join(self.crate_dir, "tests")
        self._closures = {}
        self._load_lib()
        self._modules()
        self._graph()
        self._load_tests()

    def _load_lib(self):
        self.files = []
        for root, _, names in os.walk(self.src):
            for nm in names:
                if nm.endswith(".rs"):
                    self.files.append(os.path.relpath(os.path.join(root, nm), self.crate_dir))
        self.files.sort()
        self.items, self.use_ids, self.pub_use_ids, self.refs = {}, {}, {}, {}
        for f in self.files:
            with open(os.path.join(self.crate_dir, f), encoding="utf-8", errors="replace") as fh:
                toks = skip_cfg_test_mods(lex(fh.read()))
            self.items[f], self.pub_use_ids[f], self.use_ids[f] = parse_items(toks)
            self.refs[f] = qualified_refs(toks)
        self.bin_files = {"src/main.rs"} & set(self.files)

    def _modules(self):
        """modname / descendants / re-exporters: whose paths can name a file's items."""
        self.modnames, self.desc = {}, {}
        for f in self.files:
            if f == "src/lib.rs":
                self.modnames[f], d = {"crate", self.ws_prefix}, "src/"
            elif f in self.bin_files:
                self.modnames[f], d = {"__bin_root__"}, None
            elif os.path.basename(f) == "mod.rs":
                self.modnames[f], d = {os.path.basename(os.path.dirname(f))}, os.path.dirname(f) + "/"
            else:
                self.modnames[f], d = {os.path.splitext(os.path.basename(f))[0]}, os.path.splitext(f)[0] + "/"
            self.desc[f] = {g for g in self.files if d and g.startswith(d) and g != f and g not in self.bin_files}
        self.vis_names, self.vis_files = {}, {}
        for f in self.files:
            prov, todo = {f}, [f]
            while todo:  # `pub use` re-exporters (transitively) give F's items more paths
                q = todo.pop()
                for p in self.files:
                    if p not in prov and p not in self.bin_files and self.pub_use_ids[p] & self.modnames[q]:
                        prov.add(p)
                        todo.append(p)
            names, near = set(), set()
            for p in prov:
                names |= self.modnames[p]
                near |= {p} | self.desc[p]
            # a `use` (even private) of those modules: its descendants see the imports via super
            for p in self.files:
                if p not in self.bin_files and self.use_ids[p] & names:
                    near |= {p} | self.desc[p]
            self.vis_names[f] = names
            self.vis_files[f] = near

    def _refers(self, refs, g, name, home):
        """Can code (file `g`, or a test when g is None) name item `name` of file `home`?

        From inside `home`'s module tree (`self`, `super`, `use super::*`), or by a path
        through `home`'s module or a `pub use` re-exporter of it — written out
        (`module::name`), imported (`use …::module::{name}`) or glob-imported (`module::*`)."""
        if g is not None and (g == home or g in self.vis_files[home]):
            return True
        pairs, globs = refs
        for mn in self.vis_names[home]:
            if (mn, name) in pairs or mn in globs:
                return True
        return False

    def _graph(self):
        """Nodes are (name, defining file). impl blocks attach to the nodes of their header."""
        self.definers = defaultdict(set)
        for f in self.files:
            for it in self.items[f]:
                for x in it.names:
                    self.definers[x].add(f)
        self.node_ids = defaultdict(set)   # node -> identifiers its code mentions
        self.macro_nodes = set()
        self.spans = defaultdict(list)     # file -> (first, last, nodes)
        for f in self.files:
            for it in self.items[f]:
                if it.kind == "impl":
                    keys = {(h, d) for h in it.header for d in self.definers.get(h, ())}
                    if not keys:  # no crate-local name in the header: stay conservative
                        keys = {(x, f) for o in self.items[f] for x in o.names}
                else:
                    keys = {(x, f) for x in it.names}
                    if it.macro:
                        self.macro_nodes |= keys
                for k in keys:
                    self.node_ids[k] |= it.ids
                if keys:
                    self.spans[f].append((it.first, it.last, keys))
        self.callers_index = defaultdict(set)  # identifier -> nodes whose code mentions it
        for k, ids in self.node_ids.items():
            for x in ids:
                self.callers_index[x].add(k)

    def seeds(self, f, line):
        """The node(s) whose code holds `line` (innermost span); None if no item holds it."""
        best = None
        for first, last, keys in self.spans.get(f, ()):
            if first <= line <= last and (best is None or last - first < best[1] - best[0]):
                best = (first, last, keys)
        return set(best[2]) if best else None

    def closure(self, seeds):
        key = frozenset(seeds)
        if key in self._closures:
            return self._closures[key]
        seen, todo = set(seeds), list(seeds)
        while todo:
            name, home = todo.pop()
            for caller in self.callers_index.get(name, ()):
                if caller in seen:
                    continue
                cf = caller[1]
                if (name, home) in self.macro_nodes or self._refers(self.refs[cf], cf, name, home):
                    seen.add(caller)
                    todo.append(caller)
        self._closures[key] = seen
        return seen

    # ── test side ───────────────────────────────────────────────────────────────────────
    def _load_tests(self):
        self.excluded = set()
        cfg = os.path.join(os.path.dirname(self.crate_dir), ".cargo", "mutants.toml")
        if os.path.exists(cfg):
            with open(cfg, encoding="utf-8") as fh:
                for line in fh:
                    if not line.lstrip().startswith("#"):
                        self.excluded.update(re.findall(r"binary\(([A-Za-z0-9_]+)\)", line))
        self.targets = {}
        for nm in sorted(os.listdir(self.tests_dir) if os.path.isdir(self.tests_dir) else []):
            p = os.path.join(self.tests_dir, nm)
            if nm.endswith(".rs") and os.path.isfile(p):
                self.targets[nm[:-3]] = p
            elif os.path.isdir(p) and os.path.isfile(os.path.join(p, "main.rs")):
                self.targets[nm] = os.path.join(p, "main.rs")
        self.test_text, self.test_ids, self.test_refs = {}, {}, {}
        for name, root in self.targets.items():
            text = ""
            for p in sorted(self._test_sources(root)):
                with open(p, encoding="utf-8", errors="replace") as fh:
                    text += fh.read() + "\n"
            self.test_text[name] = text
            ids = set(IDENT_RE.findall(text))
            if "CARGO_BIN_EXE_" in text:
                ids.add(BIN_TOKEN)
            self.test_ids[name] = ids
            self.test_refs[name] = qualified_refs(lex(text))
        # Source-tree walkers: list a directory AND name the source root as a string literal
        # (`.join("src")`, `"src/"`, `"../src"`). A comment mentioning `src/` is not one.
        self.walkers = {
            n for n, t in self.test_text.items()
            if re.search(r"read_dir|WalkDir|walkdir", t) and re.search(r'"(?:\.\./)?src/?"', t)
        }

    def _test_sources(self, root):
        """The target's file, its modules (`mod x;`, `#[path]`), `include!`d files, trybuild
        fixtures — recursively. Over-inclusive on purpose: an unresolvable `mod x;` pulls in
        every `x.rs` / `x/` under tests/, so a helper module is never silently dropped."""
        seen, todo = set(), [os.path.normpath(root)]
        while todo:
            p = todo.pop()
            if p in seen or not os.path.isfile(p):
                continue
            seen.add(p)
            with open(p, encoding="utf-8", errors="replace") as fh:
                text = fh.read()
            here = os.path.dirname(p)
            stem_dir = os.path.join(here, os.path.splitext(os.path.basename(p))[0])
            for rel in re.findall(r'#\[\s*path\s*=\s*"([^"]+)"\s*\]', text):
                todo.append(os.path.normpath(os.path.join(here, rel)))
            for rel in re.findall(r'\binclude!\s*\(\s*"([^"]+)"', text):
                todo.append(os.path.normpath(os.path.join(here, rel)))
            for d in re.findall(r'"tests/([A-Za-z0-9_/]+?)/\*\.rs"', text):
                fixture_dir = os.path.join(self.tests_dir, d)
                if os.path.isdir(fixture_dir):
                    todo.extend(os.path.join(fixture_dir, x) for x in os.listdir(fixture_dir) if x.endswith(".rs"))
            for mod in re.findall(r"\bmod\s+([A-Za-z_][A-Za-z0-9_]*)\s*;", text):
                for c in (os.path.join(here, mod + ".rs"), os.path.join(here, mod, "mod.rs"),
                          os.path.join(stem_dir, mod + ".rs"), os.path.join(stem_dir, mod, "mod.rs"),
                          os.path.join(self.tests_dir, mod + ".rs"), os.path.join(self.tests_dir, mod, "mod.rs")):
                    todo.append(os.path.normpath(c))
                for d in (os.path.join(here, mod), os.path.join(self.tests_dir, mod)):
                    if os.path.isdir(d):
                        for r2, _, names in os.walk(d):
                            todo.extend(os.path.join(r2, x) for x in names if x.endswith(".rs"))
        return seen

    # ── the selection ───────────────────────────────────────────────────────────────────
    def runnable_targets(self):
        return sorted(t for t in self.targets if t not in self.excluded)

    def select(self, mutant):
        """Selected targets for a mutant (`prro/src/x.rs:LINE:COL: …`) or a whole file
        (`prro/src/x.rs`); None = the FULL suite."""
        parts = mutant.split(":")
        ws_path = parts[0]
        prefix = self.ws_prefix + "/"
        if not ws_path.startswith(prefix + "src/"):
            return None
        f = ws_path[len(prefix):]
        if f not in self.items:
            return None
        seeds = None
        if len(parts) > 1 and parts[1].isdigit():
            seeds = self.seeds(f, int(parts[1]))
            if seeds is None:
                return None  # a line no item holds: do not guess
        else:
            seeds = {k for _, _, keys in self.spans.get(f, ()) for k in keys}
            if not seeds:
                return None
        r = self.closure(seeds)
        spawns_bin = any(home in self.bin_files for _, home in r)
        by_name = defaultdict(set)
        for name, home in r:
            if home not in self.bin_files:
                by_name[name].add(home)
        text_keys = [f, f[len("src/"):]]
        if os.path.basename(f) != "mod.rs":
            text_keys.append(os.path.basename(f))
        chosen = set()
        for t in self.runnable_targets():
            ids, refs = self.test_ids[t], self.test_refs[t]
            if spawns_bin and BIN_TOKEN in ids:
                chosen.add(t)
            elif t in self.walkers or any(k in self.test_text[t] for k in text_keys):
                chosen.add(t)
            else:
                for name in by_name.keys() & ids:
                    if any((name, h) in self.macro_nodes or self._refers(refs, None, name, h) for h in by_name[name]):
                        chosen.add(t)
                        break
        if chosen >= set(self.runnable_targets()):
            return None
        return sorted(chosen)


def cargo_args(selection):
    if selection is None:
        return []
    return ["--lib", "--bins"] + ["--test=" + t for t in selection]


def safe_select(crate, m):
    try:
        return crate.select(m)
    except Exception as e:  # never let the analysis shrink the suite on an error
        print(f"select_tests: {m}: analysis error ({e!r}); FULL suite", file=sys.stderr)
        return None


def read_mutants(path):
    with open(path, encoding="utf-8") as fh:
        return [l.rstrip("\n") for l in fh if l.strip()]


HEAVY = "invariant_fuzzer"  # about half the suite's test time on its own (measured 2026-12-10)


def cmd_groups(crate, args):
    """At most three cargo-mutants runs per leg — each run pays an unmutated baseline first, so
    one run per distinct selection would cost more than it saves. Mutants are pooled into
    LIGHT (selection without the fuzzer), HEAVY (with it) and FULL, and each pool runs the
    UNION of its members' selections: a superset of every member's selection is still one."""
    pools = {"light": set(), "heavy": set()}
    members = {"light": [], "heavy": [], "full": []}
    for m in read_mutants(args.mutants):
        sel = safe_select(crate, m)
        if sel is None:
            members["full"].append(m)
        else:
            kind = "heavy" if HEAVY in sel else "light"
            pools[kind] |= set(sel)
            members[kind].append(m)
    by_sel, order = {}, []
    for kind in ("light", "heavy", "full"):
        if not members[kind]:
            continue
        sel = None if kind == "full" or pools[kind] >= set(crate.runnable_targets()) else sorted(pools[kind])
        key = "FULL" if sel is None else " ".join(sel)
        if key not in by_sel:
            by_sel[key] = (sel, [])
            order.append(key)
        by_sel[key][1].extend(members[kind])
    os.makedirs(args.out, exist_ok=True)
    total = len(crate.runnable_targets())
    with open(os.path.join(args.out, "groups.tsv"), "w", encoding="utf-8") as g:
        for idx, key in enumerate(order):
            sel, ms = by_sel[key]
            with open(os.path.join(args.out, f"g{idx}.names"), "w", encoding="utf-8") as fh:
                fh.write("".join(m + "\n" for m in ms))
            with open(os.path.join(args.out, f"g{idx}.args"), "w", encoding="utf-8") as fh:
                fh.write("".join(a + "\n" for a in cargo_args(sel)))
            kind = "full" if sel is None else "select"
            count = total if sel is None else len(sel)
            files = sorted({m.split(":", 1)[0] for m in ms})
            g.write(f"{idx}\t{kind}\t{len(ms)}\t{count}/{total}\t{' '.join(files)}\n")


def load_times(path):
    """Per-target test-seconds summed over its tests, from a `nextest --status-level pass` log.
    Key: the integration-test target; `__lib__` / `__bin__` for the unit-test binaries."""
    times = defaultdict(float)
    pat = re.compile(r"^\s*(PASS|FAIL|TIMEOUT|FLAKY|LEAK)\b[^\[]*\[\s*([0-9.]+)s\]\s+(?:\([^)]*\)\s+)?(\S+)\s+\S")
    with open(path, encoding="utf-8", errors="replace") as fh:
        for line in fh:
            m = pat.match(line)
            if not m:
                continue
            bid = m.group(3)
            key = bid.split("::", 1)[1] if "::" in bid else "__lib__"
            times["__bin__" if key.startswith("bin/") else key] += float(m.group(2))
    return times


def cmd_table(crate, args):
    times = load_times(args.times) if args.times else {}
    allt = crate.runnable_targets()
    always = times.get("__lib__", 0.0) + times.get("__bin__", 0.0)
    full = sum(times.get(t, 0.0) for t in allt) + always
    per_file = defaultdict(list)
    for m in read_mutants(args.mutants):
        sel = safe_select(crate, m)
        n = len(allt) if sel is None else len(sel)
        cost = full if sel is None else sum(times.get(t, 0.0) for t in sel) + always
        per_file[m.split(":", 1)[0]].append((n, cost, sel is None, "invariant_fuzzer" in (sel or allt)))
    print(f"{'file':<58} {'mut':>4} {'FULL':>4} {'avg tgt':>7} {'fuzz':>4} {'test-s':>7} {'of full':>7}")
    tot_m = tot_c = 0
    for f in sorted(per_file, key=lambda x: -len(per_file[x])):
        rows = per_file[f]
        k = len(rows)
        avg_n = sum(r[0] for r in rows) / k
        avg_c = sum(r[1] for r in rows) / k
        tot_m += k
        tot_c += sum(r[1] for r in rows)
        pct = f"{100 * avg_c / full:5.1f}%" if full else "-"
        print(f"{f:<58} {k:>4} {sum(r[2] for r in rows):>4} {avg_n:7.0f} {sum(r[3] for r in rows):>4} {avg_c:7.0f} {pct:>7}")
    if full and tot_m:
        print(f"ALL {tot_m} mutants: summed test-seconds {tot_c:.0f} vs {tot_m * full:.0f} on the full suite "
              f"({100 * tot_c / (tot_m * full):.1f}%); full suite = {len(allt)} targets, {full:.0f} test-s")


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("cmd", choices=["groups", "targets", "table"])
    ap.add_argument("--crate", required=True)
    ap.add_argument("--mutants")
    ap.add_argument("--out")
    ap.add_argument("--times")
    ap.add_argument("items", nargs="*")
    args = ap.parse_intermixed_args()
    crate = Crate(args.crate)
    if args.cmd == "groups":
        cmd_groups(crate, args)
    elif args.cmd == "targets":
        for m in args.items:
            sel = safe_select(crate, m)
            print(f"{m}: " + ("FULL" if sel is None else f"{len(sel)} targets: " + " ".join(sel)))
    else:
        cmd_table(crate, args)


if __name__ == "__main__":
    main()
