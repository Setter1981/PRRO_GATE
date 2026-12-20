# The release sequence (`scripts/release/`)

One sequence, run by the operator, from a merged commit to a gateway that updates itself. Every
step checks the one before it; nothing reaches a site before it is complete and verified; every
step is safe to run again (one already done says so and changes nothing). The gateway's side —
what it asks, what it checks — is `rust/prro/src/update/`; the tool that signs and verifies is
`rust/prro/examples/update_sign.rs`.

| file | what |
|------|------|
| `release.sh` | the steps: `build`, `sign`, `stage`, `publish`, `promote`, `rollback`, `status` |
| `lib.sh` | its helpers (settings, the server, the outside address, the link switch, update_sign) |
| `build-on-server.sh` | the real build transport: one package for one target, on the build server |
| `settings.example` | the settings template — the real file lives OUTSIDE the repository |
| `teeth.sh` | the tests (below) |

## Settings

Copy `settings.example` to `~/.config/prro-release/settings` (or anywhere outside the repository
and give it with `--settings <file>`). It names everything of ours — the servers, folders, the
outside address, the key files; the repository names none of it. `release.sh` refuses, before it
does anything else: a missing settings file (exit 2), a settings file inside the repository, and
a key file inside the repository, the release folders or a local updates folder (exit 1).

The key files are only ever passed to `update_sign` by path. `release.sh` never reads, prints,
copies, moves or lists one, and never turns on shell tracing.

## The layout on the updates folder

```
releases/<target>/<version>-<package sha256, first 12 hex>/
    prro.pkg              the package (the gateway's .exe); the manifest's package_url
    manifest.json
    manifest.json.sig     key A's signature
    manifest.json.sig2    key B's signature
channels/<channel>/<target>  ->  ../../releases/<target>/<version>-<sha12>     (a RELATIVE link)
```

- A site's config: `manifest_url = https://<outside address>/channels/<channel>/<target>/manifest.json`.
- A release folder is written once (`stage`, create-new) and never changed, completed in place,
  overwritten or removed by these scripts. A version number is released once per target.
- Publishing to a channel is ONE rename of its link (`ln -s <release> .<target>.switching`, then
  `mv -T .<target>.switching <target>` in the channel's folder): the manifest, both signature files
  and the package change together, and the channel's path is never missing.
- The link is relative, two folders up: it resolves inside the web server's container too, whose
  root is the folder itself. This is checked by fetching through the channel over the outside
  address after every switch, never by looking at the link on the host.
- Channels: `rehearsal` (the stand), `canary` (one site PC), `stable` (the rest). Promotion points
  the next channel at the SAME release folder; nothing is rebuilt, re-signed or uploaded.

## The operator's sequence

```sh
R=scripts/release/release.sh
bash $R build <commit, 40 hex> <version>        # -> <LOCAL_DIR>/<version>-<commit12>
bash $R sign <release folder>                   # the operator: uses keys A and B
bash $R stage <release folder>
bash $R publish <release folder> rehearsal      # the operator's word, per release and channel
bash $R promote rehearsal canary
bash $R promote canary stable
bash $R status                                  # any time; reads only
```

`build`, `sign` and `stage` end with a line `next…` naming the step after it. Exit: 0 done (or already done),
1 refused by a rule, 2 usage (a wrong argument, a setting missing), 3 environment (a tool missing,
a server not answering, the build failing). A refusal is a line `REFUSED: …` and, indented, what
to do.

### 1. `build <commit> <version>`

Checks: the commit is a full id (40 hex); `GIT_REMOTE GIT_MAIN` is fetched into `GIT_REPO` now
(a commit merged a minute ago is found); the commit is an ancestor of that main; the commit's
`rust/prro/Cargo.toml` says `<version>`. Then every target of `TARGETS` is built — by default
`build-on-server.sh`: on `BUILD_HOST`, in `BUILD_DIR`, a bare clone of `BUILD_GIT_URL` is fetched,
a worktree of exactly the commit is made and checked clean (again after the build), its files get
fresh times, and that checkout's `windows/cross-build/build-one.sh <vista32|win64> rust prro prro`
builds the program; it is copied back by `scp` and its SHA-256 compared with the build server's.
The packages go into `<LOCAL_DIR>/.<version>-<commit12>.partial/<target>/prro.pkg`; with
`release.json` (commit, version, profile, when, and per target size and SHA-256) the folder is
renamed to `<LOCAL_DIR>/<version>-<commit12>/`.

Prints: the fetch, `commit … is on origin/main (now …); rust/prro/Cargo.toml there says …`, per
target `building …` and `<size> bytes, sha256 <hash>`, `built: <folder>`.
Again: `already built: <folder> — nothing changed` (after the same checks, and the packages
compared with `release.json`).
Refused: a commit not in the repository after the fetch, or not on main (1); a version other
than the commit's Cargo.toml (1); a release folder of that name whose `release.json` or packages
differ (1). Environment: the fetch failing, a build failing (the `.partial` folder is left for a
look; the next build starts it again), no package (3).

### 2. `sign <release folder> [--urgency normal|urgent] [--notes <text>]` — the operator

For each target: `update_sign sign` with key A (`issued_at` = now) into a temporary folder,
`update_sign countersign` with key B, `update_sign verify` against the PRODUCTION trust root (the
compiled-in root; `PRRO_TEST_RELEASE_ROOT` is removed from its environment) — accepted only with
at least two distinct keys; then the manifest must say what `build` recorded in `release.json`
(version, target, size, SHA-256, `package_url` = `prro.pkg`); then its `issued_at` must be later
than the current release of every channel on the server (a gateway refuses a manifest issued
before the last one it took; `sign` only READS the server, for this). Only then are
`manifest.json`, `.sig`, `.sig2` moved beside the package.

Prints: per target the tool's own lines (fingerprints only — the first 16 hex of a public key),
`signed — <version>, issued <time>, 2 distinct keys of the trust root verify`.
Again: `already signed (issued …) — nothing changed` (after verifying them again).
Refused: KEY_A and KEY_B the same file; a key inside the release folder; verify refusing (one key
alone, one key twice, a key outside the root); the manifest not matching `release.json` (a package
changed after build); `issued_at` not later than a channel's current release (this PC's clock?);
an unfinished sign — only some of the three files there (it says which to remove). Nothing is
kept after a refusal. Environment: update_sign or a key file missing (3).

### 3. `stage <release folder>`

Every target is checked signed first (files present, verify, `release.json`). Then for each:
`releases/<target>/<version>-<sha12>/` is made on the server (`mkdir`, create-new), the four files
are uploaded (package first; each create-new), the server's `sha256sum` of all four must equal
this PC's, then the four are fetched BACK over the outside address and compared byte for byte, and
`verify` runs on what came back. A record `<target>/staged.txt` is written last. No channel points
at a staged release: no gateway can see it.

Prints: `uploading into releases/<target>/<name> (the package first)`, `the server's SHA-256 of all
four files equals this PC's`, `staged — <address> answers with all four files, equal byte for
byte, verify accepts; no channel points at it`.
Again: `already staged at … — nothing changed` (the server's hashes compared with the record).
Refused: not signed; `releases/<target>/<name>` already on the server but not this release's
finished stage — an INTERRUPTED stage or another release of that name: never completed in place,
never removed by the script; it prints the `ssh … rm -r …` to run by hand after a look; the same
version already on the server as another release (a version is released once); a hash on the
server that differs; a file fetched back that differs or does not answer; what came back not
verifying. After a refusal the folder on the server is left exactly as it is.
Environment: the server not answering ssh, the outside address not reachable (3).

### 4. `publish <release folder> <channel>` — the operator's word, per release

For every target BEFORE anything is switched: the release is staged (the record), still signed
and verifying, the four files are on the server with the staged hashes (a missing `.sig2` is
refused here); the version is higher than the channel's current one (numerically, three parts)
and `issued_at` later. Then per target the link is switched (one rename; a channel that does not
exist yet is made), and the four files are fetched through `channels/<channel>/<target>/` over the
outside address and compared byte for byte with the signed ones.

Prints: `switching channel <c> to <name> (one rename)`, `channel <c> now gives <name> over <address>
(all four files equal; previous: <name>|none)`, and the roll-back command:
`to roll back: bash …/release.sh --settings … rollback <channel> <target> <previous name>`.
Again: `channel <c> already gives this release for every target — nothing changed`.
Refused (nothing switched): not staged; the signed files changed since; the staged release not
whole on the server (`…/manifest.json.sig2 is not on the server`); a version not higher; an
`issued_at` not later. If the check through the channel fails AFTER the switch (exit 1), it says
so and prints the roll-back command — gateways that fetch meanwhile refuse what they get (they
check the signatures).

### 5. `promote <from> <to>`

For every target `<from>` has: the release folder its link names is fetched over the outside
address and checked (verify, target, its package the one its manifest names, the files on the
server's disk equal to what the address serves); the version must be higher than `<to>`'s current
and `issued_at` later; then `<to>`'s link is switched to the SAME folder and checked through `<to>`.
Nothing is built, signed or uploaded. Refused: `<from>` empty; a version not higher.

### 6. `status`

Reads only. Per channel and target: `<channel>  <target>  <version>  issued <time>  sha256 <hash>
-> <name>  https 4/4  verify: accepted (2 keys)` — the four files fetched through the channel over
the outside address, the package compared with its manifest, `verify` run. A problem is a line
`… https n/4  PROBLEM: …` and exit 1.

### Rolling a channel back

`publish` and `promote` print the exact command. `rollback <channel> <target> <name>` checks the
earlier release folder as the outside address serves it (verify and the rest), refuses a version
that is not LOWER (that would be a publish), switches with the same one rename, checks through the
channel. A gateway never downgrades: those that took the bad release keep it; a roll back only
stops further installs. The fix is a HIGHER version — and higher than the bad one too, or the
gateways that took it will not take the fix. A channel's FIRST release has nothing to roll back to;
to stop installs then, remove the link by hand (`publish` prints that command too).

## What is verified, and what is not

By `teeth.sh` (Linux, in CI): every rule above, each with a canary that switches the rule's line
off in a copy of the scripts and watches its check go RED — the ancestor check, the fresh fetch,
the Cargo.toml version, two distinct keys, the manifest against `release.json`, `issued_at`,
create-new of a release folder (also an interrupted stage), the server's hashes, the fetch back,
one version once, staged before publish, the four files before the switch (`.sig2`), higher
version (publish, promote), later `issued_at`, the relative link (one level short; absolute), the
one-rename switch (a reader polling through the channel while the link flips 600 times: `rm`+`ln`
instead is caught), `mv -T`, a key inside the repository, the settings outside it, the test root
only with an `example.org` address, and no key's bytes in any output (hex or base64, also wrapped).

Not verified here, by design:

- the real server and its web server container: the stand-in runs the same `sh -c` string locally
  and serves the folder as the container should (relative links inside its root only);
- real `curl` against real TLS, and the real build server (`build-on-server.sh` ran against a
  stand-in `build-one.sh` and a local "ssh");
- real keys and the production trust root (the tests use throwaway keys and a rehearsal root;
  `TEST_TRUST_ROOT` is refused unless the address is `example.org`, so a release such a root
  accepts can never be staged where a gateway fetches);
- a gateway's own fetch across a switch: it asks the manifest, `.sig`, `.sig2` and the package in
  separate requests, so one that straddles a switch can get the old manifest and the new
  signature. The switch cannot prevent that; the gateway refuses that pair and its next check gets
  a whole release. What the switch guarantees is that the channel path always resolves to one
  whole release folder, never to none;
- two runs of `release.sh` at the same time (there is no lock: one operator runs it).

## Tests

```sh
cargo build -p prro --example update_sign --features test-support --locked      # in rust/
UPDATE_SIGN=rust/target/debug/examples/update_sign bash scripts/release/teeth.sh
TEETH_ONLY=publish UPDATE_SIGN=… bash scripts/release/teeth.sh                  # some cases only
```

`teeth.sh` needs a `test-support` build of `update_sign` (its `verify` takes the rehearsal root
of the throwaway keys it makes) and runs no cargo itself; git, coreutils and nothing from the
network. Every case runs the real scripts in a throwaway fixture with stand-ins for `ssh`, `scp`,
`curl` and the build first on `PATH`; a case passes only on the right exit code AND the right
printed reason. A line that enforces a rule ends in `# rule:<name>`: keep it so, the canaries find
the rules by those markers.
