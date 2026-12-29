# First run — installing the gateway and adding a register

Scope: bringing the Rust binary (`prro`) up on a clean machine and registering a fiscal
number (FN) on it. Everything below was driven against the real binary on 2026-12-05 except
the steps marked **not driven here** (they need the operator's key and a live DPS).

The config is **TOML**. Start from `rust/prro/etc/prro.example.toml`. The `ops/config.*.yaml` files
belong to the retired Python gateway and are not read by this binary.

## 1. Install and start — no register needed yet

**On Windows: the installer**, `prro-setup-<version>-<platform>-test.exe` (built 2026-12-23, not yet run on
a PC by a person). It puts the program in place, starts it as a Windows service with no registers, set
up for the tax service's TEST server, and opens the settings page, where registers and cashiers are added
(a listener for each in `prro.toml`: section 2). It updates an earlier installation in place. Step by
step, with its refusals and its log, and the separate production installer: `windows-installer.md`.

Without the installer — the kit's scripts, `windows/setup`: `setup-files-only.cmd` (the files), then
`gateway-install.cmd` (the same service with no registers), or `gateway-setup.cmd` and
`gateway-service-on.cmd` for registers that repeat WebCheck's.

By hand, on any system:

```bash
prro migrate --config prro.toml      # creates and migrates both databases
prro doctor  --config prro.toml      # config / DB / lock / listen-port preflight
prro serve   --config prro.toml      # runs until SIGINT / SIGTERM
```

The service starts even when:

- **DPS is unreachable.** Logged at ERROR, audit row `SUPERVISOR_DPS_UNREACHABLE_AT_BOOT`;
  the channel dials on demand. A *malformed* endpoint still fails the start.
- **The FN of a `[[listeners]]` entry is not registered yet.** Logged at ERROR, audit row
  `INGRESS_LISTENER_FN_NOT_PROVISIONED`. That port answers every request with

  ```
  HTTP 503  {"ok":false,"error_code":"FN_NOT_PROVISIONED", ...}
  ```

  Nothing sent to it reaches the inbox or the ledger.

The start still fails — on purpose — for: a non-loopback listener address, two listeners
for one FN, an invalid `driver_id`, a port that cannot be bound, a malformed DPS endpoint,
and a *registered* FN whose payment slots are broken (slot 1 must be cash).

`[supervisor] enabled = true` is required for the HTTP ingress; with it off the binary idles.

## 2. Add a register (FN)

Admin commands take the same single-instance lock as `serve`, so **stop the service first**.
The operator registry and the listeners are built once at start, so the new FN is picked up
by the next start. Adding an FN to a running service is not implemented.

```bash
# stop the service, then:

prro admin add-fn --config prro.toml \
    --fn 4000000001 --tax-number 12345678 --fiscal-mode test \
    --org-name "..." --point-name "..." --org-address "..." \
    [--vat-payer-inn 123456789012] [--no-offline] [--national-check] [--tsp] \
    [--min-offline-codes N] [--max-offline-codes N]

prro admin add-operator --config prro.toml \
    --fn 4000000001 --inn 3456789012 --name "Cashier" --key-path /path/to/key.dat
    # the key password is typed by the operator at the prompt (see admin-runbook.md §6a)

prro serve --config prro.toml
```

`add-fn`:

- `--fn` is exactly 10 digits, `--tax-number` 8–12 digits, `--vat-payer-inn` 12 digits,
  `0 <= min-offline-codes <= max-offline-codes`, and the max above the min as the two are in force
  (`0` — the gateway's `[offline]` number; both left out — the register follows the gateway):
  `OFFLINE_CODES_BATCH_NOT_ABOVE_MINIMUM` otherwise. A violation is exit 64 with nothing written.
- the business's name, the point's name and the address are printed on every receipt: an empty one
  is refused `HEADER_FIELD_EMPTY`. `prro admin set-header` changes them later
  (`admin-runbook.md` §6d.8).
- `--fiscal-mode` is required and has no default: `test` and `prod` are different registers
  and must live in different databases.
- registering the same FN twice is refused (exit 64); the first row is left as it was.
- it also seeds the FN's default tax groups, payment slots and outgress profile, and writes
  an `ADMIN_FN_REGISTERED` audit row. If that seeding fails after the FN row was written the
  error says so; `prro admin bootstrap-defaults --fn <FN>` finishes the job.

- it makes the FN's listener on the next free port and prints its address (`--port N` names the
  port), unless `prro.toml` already has a `[[listeners]]` entry for the FN — see
  `admin-runbook.md` §6d.5.

## 2a. Which registers a key may work with

Before adding a register, ask DPS what the cashier's key is allowed to work with — the same
question WebCheck asks when a key is added:

```bash
export PRRO_LIVE_DPS_JKS_PATH=/abs/path/to/key
read -rsp 'key password: ' PRRO_LIVE_DPS_JKS_PASS && echo && export PRRO_LIVE_DPS_JKS_PASS
prro doctor --config prro.toml --registers
unset PRRO_LIVE_DPS_JKS_PASS
```

```
[INFO] taxpayer / places of business:
  <tax number>  <name>  <address>
[INFO] registers available to this key: 2 (2 open)
  4000000001  каса №1  (local number 1)
  4000000002  Виїзд  (local number 2)
```

A read-only query: nothing is created at DPS. It is the signed command
`{"Command":"Objects"}` sent to `http://fs.tax.gov.ua:8609/fs/cmd` (`--registers-url` changes
the address) — the fiscal server's own address, whatever `--fiscal-mode` the register will get.

## 2b. A key file without a certificate

Bank JKS files carry the certificate next to the key. PFX files and `Key-6.dat` often carry
the key alone; the certificate then lives at the CA. For such a key the gateway keeps the
certificate in a file **beside the key, same name, extension `.cer`**:

```
D:\keys\cashier.pfx      the key
D:\keys\cashier.cer      its certificate
```

Nobody has to put it there. `admin add-operator` and `doctor --live` / `--registers` notice
that the container has no certificate, ask the CAs for it by the key's identifier (the
addresses are in the `ca_endpoints` table: the tax service's CAs, the banks, the commercial
providers), check that what came back is **this key's** certificate, and save it. From then
on the key opens without the network — the service starts with no CA in reach.

A `.cer` that is somebody else's, or not a certificate, is an error (`the certificate file …
was refused`), never a silent fallback. If no CA returns the certificate, put the cashier's
`.cer` there by hand (WebCheck keeps the ones it has used in `C:\ProgramData\WebCheck\Keys`).

## 2c. A key file that moved

The operator row keeps the path of its key file. If the file moves — another folder, another
drive letter, or the databases are carried to another computer (a `/mnt/d/…` path means
nothing to Windows) — the next start reports `OPERATOR_KEY_LOAD_FAILED` and the register
cannot sign. Point the operator at the new place:

```bash
# stop the service, then:
prro admin set-operator-key-path --config prro.toml \
    --fn 4000000001 --inn 3456789012 --key-path D:\keys\cashier.pfx
```

- The file at the new path must open **with the password already stored for the operator**
  (it is not asked again) and its certificate must not have expired — the bar `add-operator`
  sets. Otherwise nothing is changed (exit 64).
- If the file at the OLD path is still readable, the two must be the same key (same
  certificate); a different key is refused — replacing a key is not what this command does.
  If the old file is out of reach (the usual case after a move to another computer) this
  cannot be checked, and the result line says `same_key_verified=false`.
- A key-only container whose `.cer` did not travel with it gets its certificate from the CA
  again, as at registration (§2b).
- Audit: `ADMIN_OPERATOR_KEY_PATH_CHANGE_ATTEMPTED`, then `…_CHANGED` (or `…_CHANGE_FAILED`),
  with both paths and no password material.

**Moving a register to another computer** = stop the service → copy both database files
(`db_path`, `secure_db_path`; after a clean stop there is no `-wal` file beside them — if
there is one, the service is still running or was killed) and the key file → fix the paths in
`prro.toml` → `set-operator-key-path` → start. The old copy must never be started again: two
gateways on one register fork its document chain.

## 3. What each stage looks like from outside

| State | `GET /v1/status/<FN>` | `POST /v1/ingress/webcheck` |
|---|---|---|
| FN not registered | 503 `FN_NOT_PROVISIONED` | 503 `FN_NOT_PROVISIONED` |
| FN registered, no operator key | 200, `node_mode`, `shift_state: CLOSED` | 503 `OPERATOR_NOT_REGISTERED` — **not driven here** (documented in admin-runbook.md §6a) |
| FN + operator, DPS reachable | 200 | fiscalizes — **not driven here** |

## 3a. Key validity

- A shift cannot be **opened** with a key that expires within 36 hours: the request is
  refused with `422 OPERATOR_KEY_EXPIRING`, nothing is fiscalized, and the audit log gets a
  `SHIFT_OPEN_REFUSED_KEY_EXPIRING` row. Renew the key before the shift, not during it.
  (The rule and the 36-hour margin are WebCheck's; a shift that is already open keeps
  selling and can be closed.)
- `GET /v1/status/<FN>` reports `key_valid_to` and sets `key_expiry_warning` to `true` once
  fewer than 15 days remain.
- A key whose certificate has no readable end date does not load at all
  (`OPERATOR_KEY_LOAD_FAILED` at start).

## 3b. What the tax service says about the register's operators

Cashier vs senior cashier is fixed when the register's form 5-ПРРО is filed; the gateway
keeps no role of its own. `prro doctor --live` asks DPS and prints the answer — read-only,
nothing is sent or changed:

```bash
export PRRO_LIVE_DPS_JKS_PATH=/abs/path/to/key.jks
read -rsp 'key password: ' PRRO_LIVE_DPS_JKS_PASS && echo && export PRRO_LIVE_DPS_JKS_PASS
prro doctor --config prro.toml --live --fn <FN>
unset PRRO_LIVE_DPS_JKS_PASS
```

After the usual checks it prints, for the key you loaded and for every operator DPS lists:

```
[INFO] this key: cert serial=… subject key id=…
[OK]   operators: DPS lists 2 for this register (open_shift=… last_signer=… offline_allowed=…)
         - serial=… status=… role=SENIOR name=…
         - serial=… status=… role=CASHIER name=…
[OK]   this key: listed by DPS as SENIOR cashier (status=…), matched by certificate serial
```

`[WARN] this key: none of the listed operators carries …` means the list is identified by
something other than the certificate serial or the subject key id — send the output back;
the role rules (who may close another cashier's shift) are built on this answer.

## 3c. First live cycle

Open a shift, one sale, close the shift — through the service and its HTTP ingress, on the
test register: `docs/operations/LIVE_FIRST_SMOKE_RUNBOOK.md`.

## 3d. Windows

The register PCs are Windows. The binary builds there with the stock MSVC toolchain
(`cargo build -p prro --bin prro --locked`; no extra tools — `protoc` and SQLite are bundled),
and every command above is the same with `prro.exe`.

Driven on Windows 11 on 2026-12-06 with `scripts/windows/gateway-smoke.ps1` (CI runs the same
script, workflow `windows-smoke`): `--help`, `version`, `migrate`, `doctor`, `admin add-fn`,
`serve`, `GET /v1/status/<FN>`.

```powershell
.\scripts\windows\gateway-smoke.ps1 -Exe .\rust\target\debug\prro.exe -ExampleConfig .\rust\prro\etc\prro.example.toml
```

For the parallel-run rehearsal the kit (`windows/setup`) wraps these commands for a TEST
register: `gateway-setup.cmd`, `gateway-start.cmd`, `mirror-start.cmd` (see its README).

**Not driven on Windows yet:** signing with a real key, anything that reaches DPS, the test
suite. `serve` in a window stops on Ctrl+C only (there is no SIGTERM on Windows): closing the
window or `taskkill /F` is a hard stop. As a Windows service it is stopped cleanly
(`WINDOWS_SERVICE.md`); section 1's installer sets it up that way. Checked by hand on the same day: after a hard stop the next `serve` starts normally (the
leftover `.pid` file does not block it), and a second `serve` on the same database is refused
(`singleton lock: another prro process is already running`, exit 70). Recovery of a shift or
a document that was in flight at the moment of a hard stop has not been driven on Windows.

## 3e. Before a register is taken off the tax service's books

Run `prro admin check-before-deregistration --config prro.toml --fn <FN>` (or the register's
maintenance page, «Перевірити перед зняттям з обліку») before the business files the application
to cancel the register's registration in its cabinet: Order 317 (section III point 2) wants every
copy of a document issued offline, every Z report and the offline notices delivered first. The
check is read-only — it writes nothing (no audit row, as `adopt-register --dry-run`), sends no
document, and the gateway has no action that removes a register. It checks here that the
register's cashier key is loaded, the register is `ONLINE`, its shift is closed, nothing is in
flight or awaits a ruling, no document issued offline and no offline notice (a session's BEGIN /
END) is undelivered, nothing is in manual reconciliation and every Z report is delivered; then it
asks the tax service (`statusRro`, `lastChk`, with the register's own key at its own address — a
test register at the test address) that no shift is open and the register is not offline there,
and that its latest document is ours (by number or by content) and a Z report. One line per
check, then the verdict: exit 0 — can be deregistered; 65 — not yet (the blocking lines say what
to do; "worked in another program" names `adopt-register`); 75 / 77 — the tax service could not
be asked. It cannot know whether the application was filed, nor any document another program
issued on the register — the last line says so.

## 4. Not covered by this runbook

- Service unit / autostart, log rotation, key rotation, moving to another machine.
- Behaviour of a sale while DPS is down (today: no automatic switch to offline — the
  operator enters offline with `prro admin go-offline`).
- Live DPS checks: `prro doctor --config prro.toml --live --fn <FN>` (read-only probes) and
  `docs/operations/LIVE_DPS_SMOKE_RUNBOOK.md`.
