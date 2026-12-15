# CS-1R R1.2 — forward additions-only inventory gate (artifact)

**Spec:** `docs/superpowers/specs/2026-07-15-cs1r-remediation-spec.md` §4 **R1.2**.
**Machinery:** `scripts/cs1r/{inventory_gate.sh, mint_manifests.sh, inventory.py, nextest_manifest.py, source_inventory.py}`;
teeth: `scripts/cs1r/inventory_gate_teeth.sh` (no cargo, seconds; CI runs it).

## Committed inventory — sharded (2026-12-13)

The inventory is generated, committed, and **sharded** so that two PRs touching different test
files or test binaries touch different inventory files (before, every PR rewrote lines of three
big files, and every merge sent every other open PR back for a re-mint and a fresh CI run):

| path | one file per | content |
|---|---|---|
| `manifests/<profile>/<binary-id>.tsv` | integration-test / bin binary (`nextest list`) | that binary's identity rows, sorted |
| `manifests/<profile>/<package>/lib/<module file>.tsv` | module file of a crate's lib unit tests | those tests' identity rows, sorted |
| `sources/<repo path>.sha256` | in-scope source test file (R1.4) | its `<mark><TAB>path` line |
| `superseded_removals.tsv` | — (hand-kept, not generated) | the supersession registry |

`<profile>` is `test-support` or `live-dps` (`test-support,live-dps`). `<binary-id>` is the
nextest binary-id with `::` written as `/`: `prro::held_send_auto_accept` →
`prro/held_send_auto_accept.tsv`, `prro_sidecar::bin/prro_sidecar` →
`prro_sidecar/bin/prro_sidecar.tsv`. A lib unit test's module path is cut at its first test-only
module (`tests`, `test`, `*_tests`, `*_test`), which names the file it sits in:
`services::write_path::inline::tests::x` → `prro/lib/services/write_path/inline.tsv`; tests at
the crate root → `prro/lib/_root.tsv`. Two PRs adding unit tests in different modules touch
different shards.

`<mark>` is the file's **sha256 for a test file** under `rust/<crate>/tests/`, and
**`presence-only` for a production file** under `rust/<crate>/src/` (2026-12-14). Hot production
files are edited by many PRs at once, and a content hash made every pair of them conflict on that
file's shard even when git merged the code cleanly. The hash enforced nothing: the tests a src
file defines are pinned row by row by control 1, a changed hash was simply re-minted, and control
2 checks recorded paths, not hashes. Presence keeps what bites — a new src file with tests must
be recorded, a recorded one may not vanish.

A profile's shards concatenated and sorted (Python string order of the whole row) are the flat
manifest — byte-for-byte the former `manifest.<profile>.tsv`; the source shards concatenated
and sorted by path are the flat source inventory. To see the flat view:

```
python3 scripts/cs1r/inventory.py cat-manifest test-support [<rev>]
python3 scripts/cs1r/inventory.py cat-sources [<rev>]
```

There is **no aggregate file** (index, count, total hash): it would be rewritten by every PR and
bring the conflicts back. What still conflicts, by construction: two PRs that edit the **same**
test file under `rust/<crate>/tests/` (its hash shard — the merged file has a third hash, so that
shard is re-minted anyway), or that add tests at the same spot of one binary's / module file's
shard.

Identity row = `{profile}\t{package}\t{target}\t{test_name}\t{ignored}` — **profile is part of
identity** (moving a test between profiles is a delete+add, not a no-op). `target` is the nextest
`binary-id` (worktree-independent); output is sorted and deterministic.

The **two literal profile commands** (verbatim, spec §4 R1.2):

```
# profile = "test-support"
cargo nextest list --workspace --features prro/test-support \
  --message-format json --locked --target x86_64-unknown-linux-gnu
# profile = "live-dps"
cargo nextest list --workspace --features prro/test-support,prro/live-dps \
  --message-format json --locked --target x86_64-unknown-linux-gnu
```

`cargo-nextest` is pinned to **0.9.137** in CI; `cargo` is `1.95.0` via `rust-toolchain.toml`.

## The three-way control the gate enforces (on the whole concatenated set)

1. **live == committed** (per profile) — no drift; and the shard files are exactly the ones the
   mint writes (no stray, misplaced or hand-edited shard, no leftover legacy flat file).
2. **additions-only vs base** (`--pr <base-ref>`) — a removed identity row (delete / rename /
   `#[ignore]` or un-`#[ignore]` of an existing test) is forbidden unless registered (below); a
   recorded source test file path may not vanish, except a test file or helper moved out of the
   workspace with every test registered (below). A base that predates the sharding is read
   from its legacy flat files.
3. **every new source test file present in `sources/` in the same PR**, and every recorded test
   file hash matching — a new test cannot be added-then-silently-deleted.

## The supersession registry (`superseded_removals.tsv`) — no pruning after a merge

A removal vs the base must be registered **exactly** `(module, test)` by a row that is **new in
this PR**, and each row is classified against the base and the PR:

| row | when | verdict |
|---|---|---|
| pending | its test is removed vs the base in this PR | GREEN if its replacement exists in the PR |
| applied | its test is absent from the PR (hence from the base): the removal already merged | GREEN — history, nothing to prune |
| applied flag flip | inherited verbatim from the base registry, replacement == the test itself, test present | GREEN — the `#[ignore]` flip already merged |
| anything else | names a test that still **exists** in the PR with no removal vs the base | **RED** — delete the row |

A row inherited from the base cannot cover a **new** removal of the same test (it recorded an
earlier one) — that is what stops an old un-`#[ignore]` row from pre-approving a later re-`#[ignore]`.
The mint never touches the registry; rows accumulate as the supersession record.

### Tests moved out of the workspace (2026-12-15)

Another program's migration code does not belong in the gateway core (owner's ruling
2026-12-15): it is a separate package outside `rust/`, e.g. `windows/webcheck-import`. When tests
move there:

- **The replacement** is written `<package folder>@<binary-id>` in `repl_module`, e.g.
  `windows/webcheck-import@prro-webcheck-import::import` + `repl_test`. The folder must be a line of
  `out_of_workspace_packages.txt` (one explicit list, no pattern; an undeclared folder is RED).
  The gate does not trust the row: it runs `cargo nextest list --message-format json --locked` in
  that folder (the package's own pinned toolchain; only when a pending row names it, so other PRs
  build nothing more) and requires `(binary-id, test)` in the listing.
- **A removed test file** under `rust/<crate>/tests/` (`<name>.rs` or `<name>/main.rs`) may vanish
  from the source inventory when **every** test it held — the base rows of its test binary
  `<package>::<name>`, both profiles — has a NEW row with a valid replacement (in or out of the
  workspace). It needs no row of its own.
- **A removed helper** (a file under `tests/` that held no listed test, e.g.
  `tests/webcheck_fake/mod.rs`) needs a NEW path row `<repo path> - - - <reason>`, and no remaining
  test file may still include it (`mod <name>;` or a `#[path]` naming it). A path row whose file
  still exists is RED; one whose file is absent from base and PR is applied history.
- Everything else is unchanged: a removed production file under `rust/<crate>/src/` is still RED,
  a removal without a NEW row is RED, a row naming a test that still exists is RED.

Teeth: `inventory_gate_teeth.sh` T22–T32.

## Re-minting

Human-run only (like `cargo xtask update-purity-closure`); **CI never auto-mints**:

```
scripts/cs1r/mint_manifests.sh
```

It rewrites `manifests/` and `sources/` (deleting the shards of removed binaries and files) and
deletes any legacy flat file. A drift is meant to turn the gate RED so a human reviews and
re-mints. Re-minting is legitimate only when ADDING tests — the gate's additions-only control
still bites on any removal at PR time.

**Adopting a layout change on a branch cut before it:** merge `main`; resolve any conflict
under `docs/cs1r/inventory/` by taking `main`'s side (`git checkout --theirs` / `git rm` for a
file `main` deleted — `manifest.*.tsv`, `source_files.sha256`, `manifests/*/prro.tsv`);
re-mint once; commit `docs/cs1r/inventory/`. The mint rewrites every generated shard, so
whatever the conflict resolution left there is replaced.

## RP-R1-1 (teeth — empirically verified, 2026-07-16)

Each mutation makes the gate RED (each reverted after):

| tooth | mutation | RED how |
|---|---|---|
| `#[ignore]` an existing test | `#[ignore]` on `models_smoke::document_id_roundtrip_bytes` | control 1: live row `ignored` flips `false`→`true`, `live != committed` |
| add a test absent from the manifest | append `cs1r_rp_r1_1_new_test_absent_from_manifest` to `models_smoke.rs` | control 1: an extra live row not in the committed manifest |

(A delete/rename is the same class: control 1 sees the missing/renamed row live, and control 2
`--pr` rejects the removal vs base.) The sharding and registry rules are covered case by case in
`inventory_gate_teeth.sh` (each case checks the exit code AND the reason in the gate's output).
