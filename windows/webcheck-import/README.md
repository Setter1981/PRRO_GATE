# prro-webcheck-import — cashiers from WebCheck, through the gateway's own entrance

Registers the cashiers of ONE WebCheck register on a gateway register, with the key files and key
passwords WebCheck already holds — nobody types them (operator decision 2026-12-15: on the
parallel run and at migration the gateway works with the same cashier keys and passwords as the
shop's WebCheck; only the registers the operator names are moved).

**Why a separate program.** A migration from another cash-register program is a separate tool
that calls the gateway's generic `prro admin add-operator`; the gateway core reads no other
program's data (owner's ruling 2026-12-15 — the same holds for a Checkbox migration, or any
other). This package has its own `[workspace]`, is not a member of the gateway workspace under
`rust/` and depends on none of its crates.

```
prro-webcheck-import --gateway <prro.exe> --config <prro.toml> --fn <gateway register>
                     --webcheck-dir "<WebCheck folder>" --webcheck-fn <register in WebCheck>
                     [--only-inn <tax number>]... [--dry-run]
prro-webcheck-import --version
```

`--version` says which build this is and what it was built for:
`prro-webcheck-import 0.2.2+16706dfe (x86_64-pc-windows-gnu)` — the package version, `+`, the
first 8 hex digits of the commit, `.dirty` after it when the sources had uncommitted changes,
`+unknown` when built without git or outside a checkout (`build.rs`; the format every site tool
shares).

**What it reads — nothing else.** ONE file: `<webcheck-dir>\DB\<webcheck-fn>.db`, opened
read-only and immutable (no lock, no journal, nothing created beside it — WebCheck may stay
open). ONE statement: `SELECT OPERATORNAME, KEYPATH, KEYPASS, INN FROM OPERATORS`. Never another
table (`backuplog` repeats the passwords inside SQL text), another register's database, `Keys`,
`Lic`, `Backup`, WebCheck's settings; it never lists the folder. **A register in TEST mode in
WebCheck keeps its working data in `DB\<fn>_TS.db`, not in `DB\<fn>.db`** — this tool does not
read `_TS`; a cashier whose stored password is EMPTY is named so, with that hint. `KEYPASS` is
WebCheck's reversible obfuscation; the tool undoes it in memory.

**Each cashier** goes to the gateway: `<prro.exe> admin add-operator --config … --fn … --inn …
--name … --key-path … --if-absent --outcome-codes [--dry-run] [--test-register-only]`, his key
password written to the child's standard input — never on its command line, never in its
environment, never in a file, never logged. The gateway checks the key (there, opens with the
password, valid now, issued to this cashier, on the register already with it) and registers him
exactly as `add-operator` does; it answers with a token line (`ADD_OPERATOR_OUTCOME <TOKEN> …`)
and the outcome's exit code, which the tool turns into its report. `R<tax number>` rows
(WebCheck's deferred renewed keys) are never imported; a line names them. A production register
takes the cashiers of the same register only (for another WebCheck register the gateway is called
with `--test-register-only`).

**What it prints.** One line per cashier — `imported` / `would import` / `already` / `skipped` /
`left out`, the name, the last 4 digits of the tax number, the reason — then the counts. Never a
password, never a key path; the gateway's own words (which may name the key's folder) are not
relayed. Exit code: 0 — at least one cashier is (or, dry, would be) on the register; 65 — nobody
could be imported; 64 / 65 / 66 — refused (register number, gateway register unknown or
production, database missing / not WebCheck's / unreadable); 69 — the gateway program could not
be asked (not there, or older than `add-operator --outcome-codes`); 2 — the command line.

Tests: `cargo test --locked` (a fake WebCheck folder, a fake gateway, and a stand-in gateway
PROGRAM, `src/bin/gateway-stand-in.rs`, that records its arguments, stdin and environment —
test-only, never put into the kit). The gateway's side of each outcome is tested in the gateway
(`rust/prro/tests/add_operator_outcome.rs`).
