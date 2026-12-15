# Self-update (slice U1)

The gateway installs a new version of itself: a **signed** package, installed only
**between documents**, **pre-flighted** before the swap, **rolled back** if the new version
does not come up. Code: `rust/prro/src/update/`.

> **Inert until a release key is compiled in.** `RELEASE_PUBLIC_KEYS` in
> `rust/prro/src/update/manifest.rs` is EMPTY in this slice: every manifest is refused
> (`no release key is compiled into this program`), whatever the config says. To turn the
> feature on, generate the release key pair (below), add the printed public-key line to that
> list, and ship that build by hand once. There is no config switch that skips the signature
> check.

## The release (our side)

A release is three files at one address:

| file | what |
|---|---|
| `manifest.json` | JSON, `schema_version: 1`: `version` (`MAJOR.MINOR.PATCH`), `urgency` (`normal` / `urgent`), `package_url` (a name beside the manifest, or a full `https://` address), `package_size`, `package_sha256` (hex), `min_from_version` (optional), `issued_at`, `notes`, `target` (the target triple, e.g. `x86_64-pc-windows-gnu`). Unknown fields are ignored. |
| `manifest.json.sig` | one line `ed25519 <128 hex>`: a detached Ed25519 signature over the manifest's **exact bytes**. |
| the package | the whole program (`prro.exe`). Updates are cumulative: the package is the whole program and its migrations apply in order. |

The release tool (no key in the repository; keep the private key file off it):

```text
cargo run -p prro --example update_sign -- keygen --out <private key file>
cargo run -p prro --example update_sign -- sign --key <private key file> --package <prro.exe> \
    --version 0.2.0 --urgency normal --target x86_64-pc-windows-gnu --out-dir <dir> \
    [--url <name or https address>] [--min-from 0.1.0] [--notes "…"]
```

Several public keys may be listed: any one of them may sign. A key is rotated by shipping a
release that lists the new key beside the old one, signed with the old one.

**Refused** (logged, audited `UPDATE_REFUSED`, tried again at the next check): no key compiled
in; a bad signature; an unreadable manifest or another `schema_version`; an `issued_at` that
is not RFC 3339, or earlier than the `issued_at` of the last release this gateway went to
install (a replayed old manifest — an EQUAL `issued_at` is accepted, so a hotfix must carry a
later `issued_at` than the release it replaces); another `target`; a `version` not strictly newer than the
running one (no downgrade, no reinstall); a running version below `min_from_version`; a
downloaded package whose size or SHA-256 differs.

The source: a shipped build asks only `https://` addresses (plain `http://` only in a test
build) and follows NO redirect; the manifest and its signature may take 30 s in all, the
package one minute plus its size at 32 KiB/s (at most two hours) — a source that drips or
stalls is cut off, and the service's stop never waits for a check in progress.

## Config — `[updates]`

```toml
[updates]
enabled = false                # default: no loop, nothing fetched
manifest_url = "https://…/manifest.json"   # NO default; the signature is <url>.sig
check_interval_secs = 900      # clamped to 60 s … 1 day
staging_dir = "var/updates"    # default: `updates` beside the main database
restart = "respawn"            # or "exit" (code 75) — see "Restart"
preflight_timeout_secs = 180
quiet_wait_secs = 60
```

A config without the section loads as before (updates off).

No secret in an address: a `manifest_url` with a user name or password (`user@…`,
`user:password@…` before the host) refuses the config at load (the error names the setting,
not the address), and a manifest whose `package_url` carries one is refused. Whatever address
a message, a log line, `status` or the admin page names is shown without that part.

## When it installs

One function (`update::decision::decide`), used by the loop, by the operator's `install`
(command line and admin page), and once more by the install itself after the service has
stopped taking requests:

* **normal** — only when **no** register has a shift that is not closed, and nothing is in
  flight;
* **urgent** — at the first moment nothing is in flight, open shift or not.

"In flight" = a write path running; a document of any register resting in `PREPARED`,
`SIGNED`, `ENCRYPTED` or `SENDING` (a document never crosses a version boundary before it is
signed — the XML builder may differ between versions); a delivery reservation of any register
still active (`RESERVED_NOT_STARTED`, `CALL_STARTED`, or an outcome recorded and not applied —
the send fence, which also holds while a register waits in `STOP_MODE` for its held document to
be resolved); a request whose send never left and whose own document was aborted, not yet
answered by its offline re-issue (inbox row `PROCESSING`, document `ABORTED`); an operator
action running. If it
does not become quiet within `quiet_wait_secs`, the install is postponed to the next check —
never forced. The operator cannot override it.

## The install

1. **(a) quiesce** — the service stops through its ordinary graceful stop (invariant #9: the
   ingress stops taking requests, write paths and loops are joined under the shutdown grace);
   the install takes the process lock and decides again over the ledger.
2. **(b) backup** — both databases (`VACUUM INTO`, verified) into
   `<staging>/pre-update/pre-update-<version>-{main,secure}-….db`, after a free-space check.
3. **(c) pre-flight** — the new program is copied beside the current one (`prro.new.exe`
   beside `prro.exe`; `prro.new` on Linux), ITS SHA-256 is checked against the manifest, and
   that very file runs `update-preflight` against COPIES of the backups, bounded by
   `preflight_timeout_secs`, with an environment cleared down to what it needs. If it cannot
   start, times out, fails, speaks another contract version, or says it is another version:
   the package is discarded, the state says why, the service starts again on the old
   program. **Nothing was swapped.**
4. **(d) swap** — state `swapping` is written first (a failed write stops the install here:
   the files never get ahead of the state file); the current program is kept as
   `<program>.previous` (Linux: a hard link, then an atomic rename over the current name;
   Windows: two renames — a running program can be renamed, not overwritten); the checked
   `.new` is renamed into place; state `awaiting_confirmation`. A failure in between undoes
   what was done (Linux removes the hard link).
5. **(e) restart** — see below.
6. **(f) the new program's start** — it takes the main process lock FIRST (a start awaiting
   confirmation waits for it up to 30 s; a busy lock ends the start with exit 75 and NOTHING
   changed — a command or a second instance holding the database is never a reason to roll
   back), and only then, before anything binds or any migration runs, reads the state file:
   it counts the attempt, starts the core on the lock it holds (migrations, integrity
   checks), builds its registry, and writes `confirmed` **before** the boot reconciliation and
   the first request. A start that finds the state no longer `awaiting_confirmation` at that
   point does not serve (fail closed). **A start that fails before `confirmed` is ONE
   attempt**: the program hands over to itself to be tried again (a transient error — an
   antivirus holding the file during the integrity check — never rolls a good update back at
   once). The start past the 3rd attempt **rolls back** (under the lock): the
   pre-update backups are restored as the databases (the live files are set aside as
   `<db>.before-restore-<stamp>`, never deleted), the previous program is renamed back (the
   failed one kept as `<program>.failed`), state `rolled_back`, CRITICAL audit
   `UPDATE_ROLLED_BACK`, and the old program is started. **Nothing after `confirmed` ever
   restores the old database.**
   **Last line of defence:** before restoring, the rollback compares, through columns every
   version has, the fiscal facts of the live databases with the backup's: per register the
   documents (number, state, tax-service number), the chain seed and the mode, the chain seed
   transitions (T=112), the offline-code pool (all / consumed), the shifts and the offline
   sessions; in the secure database the operators. If anything differs — or a fact cannot be
   read on the live side — the rollback is **refused**: state `rollback_refused`, CRITICAL
   audit `UPDATE_ROLLBACK_REFUSED`, and no program starts until the operator decides
   (`prro admin update resolve`, below). Never restore the backup over issued documents.
7. **(g) an interrupted swap** is repaired at the next start from the program itself: its
   SHA-256 equals the package's (`package_sha256` in the state) — swapped (confirmed at this
   start); otherwise — not swapped (`.new` and a Linux `.previous` link removed, the old
   program serves on). A `swapping` state without `package_sha256` stops the start (fail
   closed). The pre-flight child runs with its environment cleared down to `SystemRoot` /
   `windir`, `TEMP` / `TMP` / `TMPDIR`, `PATH`, `USERPROFILE`, `APPDATA`, `LOCALAPPDATA`,
   `HOME` and `RUST_LOG=error` (it reads no other variable: config, migrations and the
   integrity checks use only the paths given).

Every step is audited (`entity_type = 'update'`: `UPDATE_INSTALL_STARTED`, `UPDATE_BACKED_UP`,
`UPDATE_PREFLIGHT_PASSED` / `UPDATE_PREFLIGHT_FAILED`, `UPDATE_ABORTED`, `UPDATE_SWAPPED`,
`UPDATE_CONFIRMED`, `UPDATE_ROLLED_BACK`). Audit rows written after the backup live in the
database that a rollback sets aside; the state file is the durable record.

### The state file

`<program>.update-state.json` next to the binary, written atomically (temporary file,
`fsync`, rename, `fsync` of the folder). Fields: `schema_version` (1), `phase`
(`quiescing`, `backed_up`, `preflight_passed`, `swapping`, `awaiting_confirmation`,
`confirmed`, `rolling_back`, `rolled_back`, `not_installed`, `rollback_refused`),
`from_version`, `to_version`, `urgency`, `package`, `package_sha256`, `issued_at`,
`backup_main`, `backup_secure`, `db_path`, `secure_db_path`, `attempts`, `db_restored`,
`last_result`, `updated_at`. **An unreadable state file stops the start** (the program cannot
know whether an update awaits confirmation): look at it, and either delete it (no update
pending) or fix it.

**FROZEN CROSS-VERSION CONTRACT (from U1 on, pinned by a golden-file test in
`update::state`).** The file is written by one version and read by another (after a crash in
the middle of a rollback the OLD program finishes from a file the NEW one wrote). Every field
and phase name keeps its name and meaning; a later version may only ADD fields (an older
reader ignores them and reads a higher `schema_version` as far as it knows it) and may add
phases only for steps before `swapping`. A phase a program does not know, `schema_version`
0, or a file that is not JSON stops the start (fail closed).

### The pre-flight contract (FROZEN from U1 on)

```text
prro update-preflight --config <path> --db <main copy> --secure-db <secure copy>
```

The new program parses the config, replaces the two database paths with the copies, and starts
its core on them as `serve` does before serving — the process lock beside the copy,
`PRAGMA quick_check`, the migrations of both databases, `quick_check` again — then a full
`PRAGMA integrity_check` of both. No listener, no network, no other file. It prints ONE line,
`PRRO_UPDATE_PREFLIGHT {json}` with `contract` (1), `ok`, `version`, `stage`
(`config` / `boot` / `integrity` / `done`), `error`, `main_schema`, `secure_schema`, and exits
`0` (passed) or non-zero. The old program accepts only exit `0` AND `ok: true` AND
`version` = the manifest's version. Every later version must keep this command and this line.
(`--secure-db` is required: without it the pre-flight would migrate the LIVE secure database.)

## Restart — what the installer configures

* **Windows service** (`prro service install`): nothing new. Before the service stops for the
  hand-over it starts a detached helper of the program now in place, `prro service
  start-again --name <name>`, which waits until the service is stopped and starts it (the
  service manager's restart actions apply to crashes only). Needs nothing beyond the
  LocalSystem account the service already runs as.
* **Console / scheduled task / logon autostart** (`prro serve`): `restart = "respawn"` (the
  default) starts the program now in place with the same arguments, then exits `0`.
* **systemd or another service manager**: `restart = "exit"` exits with code **75**; the unit
  needs `Restart=on-failure` (or `RestartForceExitStatus=75`).

The same hand-over is used when an install changed nothing but the database is still held by
this process after the stop (a write path the shutdown grace cut short keeps the stopped app):
a fresh process of the SAME program takes over and this one exits, releasing what the stray
task held. A process started by a hand-over waits up to a minute for the database lock
(`PRRO_HANDOVER_LOCK_WAIT_SECS`, set by the hand-over). The stop never waits for a check of the
update source: a download is cancelled between reads (one read waits at most 5 s) and joined
before the service's loop ends; one download at a time per package file (`<package>.part.lock`).

## Commands while an update is not finished

While the update state is `swapping`, `awaiting_confirmation`, `rolling_back` or
`rollback_refused`, **every command that takes the database to change it is refused** —
`migrate`, the admin ledger commands (`go-online` / `go-offline`, `request-offline-codes`,
`check-held`, `resolve-operator-pending`, `recheck-tip`, `reset-stop-mode`, …), the settings
commands (`add-fn`, `add-operator`, …), `restore-backup`: a rollback would put the pre-update
databases back and silently undo what the command changed (a chain seed moved by an
offline-code request, a register taken online, …). The check is made in ONE place, where these
commands take the process lock (`runtime::singleton::acquire` / `acquire_for_settings`), for
the program running the command (its state file). An unreadable state file refuses too.
`doctor`, `admin update status` and `admin update resolve` stay available. What to do: start
the service (the new program confirms itself or is rolled back), or, after a refused rollback,
`resolve`.

## Operator surface

* `prro admin update status | check | install --config <prro.toml>` — answered by the RUNNING
  service through its control channel (`POST /v1/update`); with the service stopped only
  `status` answers (from the state file). `install` exits `75` when the rules do not allow it
  now, with the reason.
* `prro admin update resolve --retry | --confirm --config <prro.toml>` — the way out of a
  REFUSED rollback (audited CRITICAL `UPDATE_RESOLVED`): `--retry` tries the program in place
  again (state `awaiting_confirmation`, attempts reset; also allowed when the attempts of an
  `awaiting_confirmation` are used up), `--confirm` declares the program in place good
  (`confirmed`). Refused in any other state, and beside a running service. It runs by the
  command itself — in these states no service runs, so the admin page cannot offer it. There
  is no "restore anyway" in this slice.
  **Fact (sqlx, verified by a test):** a program refuses a database that holds a migration it
  does not know (`VersionMissing`; `ignore_missing` is set nowhere). So after a FORWARD
  migration the previous program cannot run on that ledger, and the only exits from a refused
  rollback are: the program in place comes up (`--retry`), or a fixed newer release is put in
  place by the installer and then `--retry`; `--confirm` when the program in place is known to
  be good.
* The admin page, "Шлюз" → "Оновлення програми": running version, staged version, state of the
  last update, last result, and one button "Встановити зараз" — the same `install`.

## Known limits of this slice

* **Windows gap.** Between the two renames of the swap (and of a rollback) the program's name
  does not exist for a moment. A power loss exactly then leaves no `prro.exe` to start: rename
  `prro.exe.previous` back to `prro.exe` by hand, and the next start finishes the job from the
  state file. Linux has no such gap.
* The program started in `awaiting_confirmation` is not checked to BE the new version (a
  program put back by hand is confirmed as if it were).
* The staged release is held in memory: after a restart the next check downloads it again
  (the verified package already in the staging directory is reused, not re-downloaded).
* Old pre-update backups and `<program>.previous` / `.failed` are not pruned.
* The whole service with the supervisor ON is driven in-process (`update::serve`): the
  operator's check and install through the control channel, the stop, the install and the
  hand-over. The confirmation with the supervisor on is covered by the pieces (the supervisor
  calls `confirm_if_pending` before the boot reconciliation) and, with the supervisor off, by
  a real-process test.
* `test-support` (which can inject a release key) is a compile error in an optimised build.

## Not in this slice

Channels and staged rollout; the licence server as the manifest carrier; Windows code
signing; updating the 1C-side components; a "withdrawn versions" list; a signed downgrade.
