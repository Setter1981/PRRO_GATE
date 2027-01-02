# The Windows installer: what it does, step by step

For support. `prro-setup-<version>-<platform>-test.exe` or `-production.exe` (`windows/installer`), a wizard in Ukrainian named
«ПРРО шлюз». It sets nothing up itself: every step is `installer.ps1`, which calls the kit's own
scripts (`windows/setup/rehearsal.ps1`, `setup.ps1`) — the ones behind the `.cmd` files.

**State, 2026-12-23:** built and its contents checked on Linux. **Not run on any Windows PC yet**; the
first run is CI's `windows-smoke` (silent, the gateway only), then a person's on a test PC. Not signed:
Windows shows "Unknown publisher", and SmartScreen may ask.

## Where it works

- `win64` — 64-bit Windows; `vista32` — the 32-bit programs, for 32-bit Windows.
- **Windows PowerShell 3.0 or later is required** (every step is a script). Where it is older the
  installer refuses at its start, before the first page, and changes nothing.
  **Windows Vista is thereby excluded**: its last PowerShell is 2.0. So is Windows 7 as installed (2.0)
  until Windows Management Framework 3.0 or later is put on it.
- Smart App Control switched on: refused (Windows would not run unsigned programs).
- A tax service address is not asked: it is the installer's own (the next section). Nothing in the wizard
  offers the other one.

## Тестовий і бойовий комплект

Two separate installers. The mode is chosen when the installer is built, never on the PC.

| | `…-test.exe` | `…-production.exe` |
|---|---|---|
| what its gateway does | documents go to the tax service's test server: not fiscal receipts | **real fiscal receipts** |
| `[supervisor.dps] endpoint` in a new `prro.toml` | `https://cabinet.tax.gov.ua:9443` | `https://prro.tax.gov.ua:443` (the tax service's own document, `docs/dps_protocol/252407.md`) |
| everything else in `prro.toml` | — | the same |
| registers | test ones; the settings page refuses a fiscal register, because the address is the test one | fiscal ones; a register added as a test one still goes to the test server |
| the parallel run (`GatewaySetup`, `GatewayAddRegister`, the mirror) | as before | refused: the mirror repeats recorded receipts, and here each would be a real one |

The mode is in the file's name, in the window's title of every page, in the pages' headers, in the list
of installed programs, in the log, and in the kit as `kit-mode.txt` (no such file: a test kit).

**Who may build the production one:** only on the operator's word for that very release:
`build.sh --mode production --i-have-the-operators-word`; without the second flag it refuses. No script
here passes it: `build-kit.sh` and CI build the test one.

**A production installer is never run on CI, a build server or a developer's PC**: a gateway set up for
production may contact the production tax service even with no registers. The scripts refuse it where
the variable `CI` or a test override `PRRO_RIG_*` is set. It is checked by its text only
(`rehearsal.ps1 -Action GatewayInstall -DryRun` prints the whole `prro.toml` and changes nothing).

**The two never share a database.** The first installation writes its mode to
`%ProgramData%\PrroWebCheckRig\gateway\installed-mode.txt`; a gateway from before that record is known by
its address in `prro.toml`. An installer of the other mode refuses («Тут встановлено тестовий шлюз.
Бойовий ставиться окремо, на чисту базу.»), exit 3, nothing changed. There is no conversion.
The gateway's own update replaces `prro.exe` only: the mode stays.

### From test to production on one PC

Uninstalling keeps the data, so the production installer goes on refusing until a person moves it:

1. Close the shift, stop the cash-register program, close 1C.
2. Uninstall the test gateway («Програми та засоби»). The services are gone, the data stays.
3. As an administrator rename `%ProgramData%\PrroWebCheckRig` (for example, to `PrroWebCheckRig-test`), and
   `%ProgramData%\PRRO\answer` if it is there. Rename, do not delete: it is the archive of the test
   work and holds the keys that were entered.
4. Run the production installer. It is a new gateway: registers, keys and cashiers are entered again, and
   the PIN is the factory one again.

Back from production to test the same way, but **never while the production gateway holds documents not
delivered to the tax service** (offline ones above all): in the renamed folder nobody delivers them.

## The wizard

Welcome → components (the folder is shown there; it is fixed) → «Оновлення і звіти» (a new gateway only)
→ installation → finish. No licence page.

| component | what the wizard does |
|---|---|
| Шлюз (required) | installs it and starts it as a Windows service |
| Відповіді 1С замість WebCheck | puts the files there; Start menu → «Завершити налаштування - відповіді 1С» runs `webcheck-answer-service-on.cmd` in its own window. It needs register pairs first (`mapping.cmd` in the program folder); the switch itself is `webcheck-answer-on.cmd` (`webcheck-replacement.md`) |
| Друк чеків | puts the files there; Start menu → «Завершити налаштування - друк чеків» runs `print-service-on.cmd`: installs and starts the service. No printer has to be named in its settings file: the program that prints describes it (the answers to 1C need one by name) |

A component already on the PC is ticked and cannot be cleared: it is updated with the gateway.

### «Оновлення і звіти»

| box | at first | what it sets |
|---|---|---|
| Надсилати статистику та помилки | ticked | consent level 1: `prro admin telemetry --level 1` |
| Надсилати розширену діагностику | ticked | level 2: `--level 2`; only together with the first box. **Carries whole receipts**: every document with a problem (goods, prices, amounts, payments, the cashier's name and tax number, the XML) and, for a problem of the tax service, the ledger or the watchdog, the register's previous document too, even a good one |
| Оновлювати тільки по кнопці | not ticked | `prro admin update auto off` |

Neither of the first two — level 0, nothing is sent. They are the gateway's own switches, the same as on
its page «Шлюз», set by its own commands once the settings page answers; if one cannot be set, the
installer says which and ends with exit 2 (the gateway works). What the boxes start with is the
operator's decision (2026-12-24, both report boxes: convenient for support), two lines at the top of
`setup.nsi`. A silent installation without `/REPORTS` sends nothing.

**Over settings that are there already** (`prro.toml`) the page is not shown and nothing of this is
changed; the components page says so.

A new gateway gets `[updates] enabled = true` with the address of the channel **stable** for its build
(`…/channels/stable/<target>/manifest.json`), and the collector's address in `[telemetry]`. The
parallel-run setup (`gateway-setup.cmd`) keeps its own: updates off.

**The level is stored, but a new installation cannot report yet**: the collector takes a new one only with
an enrolment key (`[telemetry] enrollment_key`), and the installer carries none — it is a secret. Until
there is a key the collector refuses the reports.

## The steps

| # | step | what happens | if it fails |
|---|---|---|---|
| 1 | Check (before the first page) | changes nothing. Refuses: no administrator rights; Smart App Control on; a **newer** `prro.exe` installed (it is asked `prro.exe version`), or one that does not answer; an update the gateway began itself is not finished (`prro.exe.update-state.json` beside `prro.exe`: any phase but `confirmed`, `rolled_back`, `not_installed`, or a file that cannot be read); the kit's services installed from another folder; a gateway of the other mode (test / production) here; a data folder, its `gateway` or its `prro.toml` owned by an ordinary user (the refusal gives the `icacls` command); 1C open while our add-in is on the PC | exit 3 |
| 2 | Stop | the answering and printing services are stopped (they stay registered, with their printers and addresses); the gateway's is taken off by `GatewayServiceOff`; anything still running from the folder is named and refused. What was stopped is kept in `installer-stopped.json` until it is started again | what was stopped is started again; exit 2 |
| 3 | Backup | only where a gateway is set up: both databases (with `-wal` / `-shm` if there), `prro.toml` and the old `prro.exe` are copied to `gateway\installer-backup\<time>`. The gateway has no command that makes a backup, so this is a copy of files, taken after the service has stopped and only if nobody holds them | as 2 |
| 4 | Trust | Defender exclusions for the kit's three folders, as `setup.cmd` adds; recorded, removed by the uninstaller | a warning in the log |
| 5 | Files | written to `%ProgramFiles%\PrroWebCheckRig`; then the uninstaller, the entry in the list of installed programs, the Start menu | as 2, naming the file |
| 6 | Gateway | `rehearsal.ps1 -Action GatewayInstall` (`gateway-install.cmd`). A new PC: `prro.toml` with no registers, both databases, an empty mapping. Settings that are there are left byte for byte. Then the folder's rights, the service `PrroRehearsalGateway`, its start, and a wait (at least a minute) until the settings page answers. Then what step 2 stopped | the files stay installed; the gateway's log and the copies are named; exit 2 |

The finish page has a ticked box that opens the settings page (`http://127.0.0.1:8443/`, or the next free
port up to 8452). It is asked for a PIN: the factory one is 2101 and must be changed
(`admin-runbook.md`).

**A register added on the settings page gets no requests from the cash-register program until it has a
listener in `prro.toml` (`[[listeners]]`), and a listener added there takes effect after the service is
restarted** — the page says so itself, and so does the installer's last page.

Do not add the FIRST register with `gateway-add-register.cmd` on a gateway installed this way: it counts
the new port from the registers already there and, with none, takes port 1. Known, not fixed yet.

## Silent

```
prro-setup-<version>-win64-test.exe /S [/REPORTS=0|1|2] [/UPDATEBUTTONONLY]
"C:\Program Files\PrroWebCheckRig\uninstall-prro.exe" /S _?=C:\Program Files\PrroWebCheckRig
```

Exit codes: 0 — done; 3 — refused, nothing changed; 2 — a step failed. The gateway alone is
installed (plus the components already there). `_?=` makes the uninstaller run in place, so that
its exit code can be waited for; its own file and the empty folder go a few seconds after it ends.
Without `_?=` it copies itself to the temporary folder and the command returns at once with 0: the result
is then in its log (that is also how Windows and the Start menu start it). `/D=` is not offered: the folder is fixed. Without `/REPORTS`
nothing is sent (0): nobody saw the page. Another value is refused. Over an existing gateway both are
ignored.

## The log

`prro-setup.log` beside the installer (in `%TEMP%` if nothing can be written there), added to at every
run: every step, every line the scripts printed, the exit codes. The uninstaller's:
`%ProgramData%\PrroWebCheckRig\prro-uninstall.log`. A failure shows the script's own last lines.

## Removal

Refused while an update of the gateway is unfinished, while 1C is open, or **while the gateway answers
1C** (then first `webcheck-answer-off.cmd`). Otherwise: the services are taken off by the scripts' "off"
actions, then `setup.ps1 -Uninstall` (what `uninstall.cmd` does: 1C's entry given back to WebCheck, our
Defender exclusions removed), then the files the installer put there. **The databases, the keys, the
settings, the logs and the copies stay in `%ProgramData%\PrroWebCheckRig`**, and the answering service's in
`%ProgramData%\PRRO\answer`; nothing ever deletes them.

## The way back after an update

Not automatic. Stop the service; put `prro.exe` and both databases of
`gateway\installer-backup\<time>` back **together** (an older program refuses a newer database) and start.
**Only if no document was issued since**: documents issued after the copy are not in it, and a gateway
that does not know its own latest documents breaks the register's chain. In doubt — support first.

## Self-update

The folder and `prro.exe`'s place in it are what the self-update expects (`self-update.md`): it goes on
working as after the scripts. Its files beside `prro.exe` (`prro.exe.previous` and the like) are left
alone by an installation and removed by the uninstaller. After a self-update the version in Windows'
list of installed programs stays the installer's: only the installer writes it.

## Building

`windows/installer/build.sh --kit <kit folder> --out <folder>` (its first comment has the rest);
`windows/cross-build/build-kit.sh` calls it when `PRRO_TEE_DLL` is set. It builds the test installer
unless told otherwise («Тестовий і бойовий комплект»). What is left out of the kit:
`windows/installer/excluded.txt`. Beside the installer a `.txt` lists what is in it and what is not.
