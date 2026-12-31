# Parallel-run kit — setup

One folder the operator double-clicks on the register PC: the WebCheck tee
(`windows/webcheck-tee`) and the mirror (`windows/webcheck-mirror`), with an installer that
asks for Administrator rights itself, refuses while 1C is running, checks the DLL before
touching anything, and can be undone.

```
# GATEWAY_EXE is required: the Windows build of the gateway (FIRST_RUN_RUNBOOK.md, 3d)
GATEWAY_EXE=/path/to/prro.exe windows/setup/build.sh     # → dist/PrroWebCheckRig/ and .zip
GATEWAY_EXE=… MIRROR_EXE=/path/to/prro-webcheck-mirror.exe windows/setup/build.sh   # prebuilt mirror
GATEWAY_EXE=… TAP_EXE=/path/to/maria304-tap.exe windows/setup/build.sh   # prebuilt Maria-304 tap
GATEWAY_EXE=… PRINT_SERVICE_EXE=/path/to/print-service.exe windows/setup/build.sh   # prebuilt print service
```

| In the kit | |
|---|---|
| `setup.cmd` → `setup.ps1` | Windows pre-flight (below) → 1C closed? → `smoke.ps1` → Defender exclusions → copy to `%ProgramFiles%\PrroWebCheckRig` → `Unblock-File` there → `install.ps1` → `status.ps1`. `setup.ps1 -DryRun` looks only. |
| `uninstall.cmd`, `status.cmd` | `setup.ps1 -Uninstall` (elevated: the tee's `uninstall.ps1`, then exactly the recorded Defender exclusions — kept if the tee could not be removed — and, once the gateway is no longer a service, its firewall rules `PRRO Gateway <port>`) and `setup.ps1 -Status` (the tee's `status.ps1`, the pre-flight lines, the recorded exclusions, who has access to the gateway folder) |
| `summary.cmd PROD=TEST` | `prro-webcheck-mirror translate --summary` over every recorded day — counts only |
| `gateway-setup.cmd` | `rehearsal.ps1 -Action GatewaySetup [-DryRun]`: reads WebCheck's `settings.ini` and the answers file (below), prints one summary, asks one `Y`, writes `prro.toml` (demo DPS, a listener per register) and `rehearsal.settings.json` (the mapping, pre-filled), then `prro.exe migrate`, `admin add-fn --fiscal-mode test` (offline codes from WebCheck; a placeholder header — «Тестове підприємство», «Репетиція», «Тестова адреса»: the gateway adds no register without one, `admin set-header` changes it), `prro-webcheck-import.exe` per chosen register (it calls `prro.exe admin add-operator` per cashier; fallback: `admin add-operator`, the gateway prompts for the key password). Refuses to run over an existing setup. |
| `gateway-install.cmd` | `rehearsal.ps1 -Action GatewayInstall`: the gateway with **no registers**, straight as a Windows service (test DPS; updates on, channel `stable`); it waits until the settings page answers. Asks nothing; `-Reports 0\|1\|2` and `-UpdatesByButton` set the consent to reports and "updates only by the button" on a new one. Settings and databases already there are left as they are. What the installer calls (`../installer`, `docs/operations/windows-installer.md`). After it `gateway-setup.cmd` refuses: the gateway is set up. |
| `prro-webcheck-import.exe` | `windows/webcheck-import`: the cashiers of one WebCheck register, with the keys and passwords WebCheck holds, registered through the gateway's `admin add-operator --if-absent --outcome-codes` (password on its stdin). The gateway core reads no other program's data. |
| `gateway-start.cmd`, `mirror-start.cmd` | the gateway (`serve`, output to `gateway\serve.log`) and the mirror (`run --follow --include-refused`) — one console window each, Ctrl+C to stop |
| `autostart-on.cmd`, `autostart-off.cmd` | a `.cmd` in the user's Startup folder that starts both at sign-in; no service, no scheduled task, no Administrator rights |
| `gateway-service-on.cmd`, `gateway-service-off.cmd` | the gateway as a Windows service (`prro.exe service install … --name PrroRehearsalGateway`, then `Start-Service`; `service uninstall`). Ask for Administrator rights themselves. With the service installed `gateway-start.cmd` refuses, the autostart entry starts the mirror only, and the status names the service. See `docs/operations/WINDOWS_SERVICE.md`. |
| `print-service-on.cmd`, `print-service-off.cmd` | the print service (`rust/print-service`, `docs/operations/print-service.md`) as the Windows service `PrroPrintService`: `rehearsal.ps1 -Action PrintServiceOn / PrintServiceOff`. "on" puts the starter settings `print-service.toml` into `%ProgramData%\PrroWebCheckRig\print-service` if there are none (no printer has to be named in them), installs and starts the service and asks it for `GET /v2/about`; over an installed one: starts it again with the settings as they are now (refused when that service is not this kit's). **Windows Firewall:** when the address in force is not loopback, "on" adds one inbound rule, `PrroPrintService` — TCP, the service's port, this kit's `print-service.exe` only, private and domain networks — which lets **every computer of those networks** print (no password). `print-service-on.cmd -PublicNetworks` makes it cover the public profile too, until the next run without the switch; without it, on a network Windows calls public, "on" says that other computers will not reach the service and shows the two ways out (not before Windows 8, which has no `Get-NetConnectionProfile`); each run removes it first, so there is never a second one, and with loopback there is none. "off" removes the rule and leaves the settings and the log. What to decide is in `rig-print.ps1`, pure functions (`tests/answer-mode-tests.ps1`). **"on" as it is now, the rule included, has not been run yet** (2026-12-28). Nothing else in the kit turns it on; the gateway is not involved. Ask for Administrator rights themselves. |
| `print-service-trial.cmd` | `print-service-trial.ps1`: a trial of the print service under a service name, folder and port of its own (install → failed start → start → `GET /v1/printers` → test page into a folder → the same on a printer described in the request → stop → uninstall → install, start and `GET /v2/about` with no settings file → uninstall), one line per step, nothing left behind when it passes. Run from the unpacked kit; `setup.cmd` does not copy it. **Not run yet** (2026-12-23) |
| `webcheck-answer-service-on.cmd`, `webcheck-answer-service-off.cmd` | the answering service (`prro-webcheck-mirror answer`) as the Windows service `PrroWebCheckAnswer` on `127.0.0.1:18090`: `rehearsal.ps1 -Action AnswerServiceOn / AnswerServiceOff`. Its registers, cashiers and payment forms are the mapping's; its printers are asked of the print service (one: every register's; several: one question per register). It switches nothing by itself. "off" is refused while the gateway answers 1C |
| `webcheck-answer-on.cmd`, `webcheck-answer-off.cmd`, `webcheck-answer-status.cmd` | `rehearsal.ps1 -Action WebCheckAnswerOn / WebCheckAnswerOff / WebCheckAnswerStatus`: 1C's add-in `AddIn.vk_WebCheck` is answered by the gateway, or as before; which of the three conditions the PC is in. See **The gateway instead of WebCheck** below and `docs/operations/webcheck-replacement.md` (in the kit: `webcheck-replacement.txt`) |
| `webcheck-answer-trial.cmd URL REGISTER CASHIER` | `webcheck-answer-trial.ps1`: the whole chain once, without 1C, on ports (18098, 9128) and in a `%TEMP%` folder of its own. **Issues real documents of the register it is given**, after the word `yes`; never closes the shift; registry and installed services untouched. **Not run yet** (2026-12-23) |
| `setup-files-only.cmd` | `setup.ps1 -FilesOnly`: everything `setup.cmd` does but the tee: WebCheck's entry points stay as they are. For a PC without WebCheck, or one going straight to `webcheck-answer-on.cmd` |
| `print-session-on.cmd`, `print-session-off.cmd` | a terminal server: the print service in every user's session (`print-service session`), `rehearsal.ps1 -Action PrintSessionOn / PrintSessionOff`. "on" writes one value, `PrroPrintSession`, into `HKLM\SOFTWARE\Microsoft\Windows\CurrentVersion\Run` (Windows runs it at every user's logon; Task Manager shows it under Startup) with the same settings file as above and `-PrintBasePort` (9200). With no printer in the settings it says who needs one there (the answering service) and goes on. Refused when the kit is not under `%ProgramFiles%`. "off" removes the value and stops nothing: the running ones end at logoff. Ask for Administrator rights themselves. **Not run yet** (2026-12-23) |
| `print-session-trial.cmd` | `print-session-trial.ps1`: a trial of the same in the current session, on a folder and port of its own, without Administrator rights: start → a second start is refused → `GET /v1/printers` → the status of `@default` → a test page into a folder → stop; with `-RealPrinter` also a test page on the default printer. Run from the unpacked kit; `setup.cmd` does not copy it. **Not run yet** (2026-12-23) |
| `journal.cmd`, `rehearsal-status.cmd` | counts of the comparison journal; what is set up and running |
| `reconcile.cmd [--date YYYY-MM-DD \| --last] [WEBCHECK=TEST]` | `rehearsal.ps1 -Action Reconcile`: `prro-webcheck-mirror reconcile` for the pair (or every pair of the mapping) with the mapping's ports, the comparison journal and the spool — each shift's Z, WebCheck's beside the gateway's, `EQUAL` / `DIFFERS (n lines)`; numbers only. Checked by `tests/reconcile-tests.ps1` (Windows PowerShell 5.1, a stub mirror) |
| `maria-tap-on.cmd` | `maria-tap.ps1 -Action On`: asks the Maria-304's address, copies the tap (`windows/maria304-tap`) to `%ProgramFiles%\PrroMaria304Tap`, closes its spool folder to all but SYSTEM and Administrators, installs and starts it as the Windows service `PrroMaria304Tap` on `127.0.0.1:9104`; over an installed one: stop, replace the program, start |
| `maria-tap-off.cmd` | `maria-tap.ps1 -Action Off`: stops and removes the tap's service and its program folder (refused while 1C is connected through it — put 1C's old connection string back first); the spool stays |
| `maria-tap-status.cmd` | `maria-tap.ps1 -Action Status`: the tap's service and what its heartbeat says (the three ask for Administrator rights themselves, from the script) |
| `README.txt` | the operator's instructions (Russian) |

The kit's `.ps1` files and `README.txt` are written with a UTF-8 byte-order mark and CRLF by
`kit-scripts.sh` (called by `build.sh` and by the installer's build): Windows PowerShell 5.1 reads a script without the mark as ANSI and would garble the
Russian messages. The sources here have neither.

## The gateway instead of WebCheck

What the three actions decide is in `rig-answer.ps1`, pure functions over what was read
(`tests/answer-mode-tests.ps1`); `rehearsal.ps1` reads, asks and calls the tee's own scripts.

| Condition | Registry | "off" does |
|---|---|---|
| WebCheck alone | none of the four ProgIDs is ours | nothing |
| `tee` | ours, `AddInMode` = `tee` or none | nothing |
| `answer`, the tee was in use before | ours, `answer` | `mode.ps1 -Mode tee` |
| `answer`, it was not | ours, `answer`, `InstalledFor` = `answer` | `uninstall.ps1`: WebCheck's class is given its ProgID back |
| `answer`, no WebCheck on the PC | ours, `answer`, `AddInNothingBehind` = `1` | `uninstall.ps1`: the ProgID is removed |

"on" refuses, changing nothing, unless the gateway answers `GET /v1/status/<fn>` for **every** register
of the mapping, and the answering service is installed, answers `GET /v1/addin/state` and was
installed with the same registers at the same addresses. It names every running `1cv8*` process and
asks for the word `yes` (which of them holds the add-in cannot be told simply: a 64-bit PowerShell
does not see a 32-bit 1C's modules); then `install.ps1 -Mode answer`, with `-WithoutWebCheck` where
no WebCheck is registered. `-DryRun` shows, for "on", "off" and the service's "on". The kit's
registers are TEST ones, and "on" says so.

The service runs as LocalSystem; its state and journal are in `%ProgramData%\PRRO\answer`, readable by
every user of the PC by default (mirror's README, **The state file**). Its heartbeat goes to the
companions folder, as the mirror's does.

**Not verified:** nothing of this has run on a PC — not the service, not "on" / "off", not the trial.
The decisions and the tee's scripts are tested on stand-ins only.

## Gateway setup: what it reads, from where

`gateway-setup.cmd` asks nothing but one confirmation when WebCheck is installed and the
answers file is in the kit.

- **WebCheck** (`rig-webcheck.ps1`): `%ProgramData%\WebCheck\settings.ini` (cp1251) — `[Fns]`
  `1=`, `2=`, … and per register `[F1]`, `[F2]`, …: `TIN`, `FiscalMode` (1 production, 0 test,
  anything else counted as production), `PrinterWidth` (shown only: the gateway sets paper width
  in its admin UI), `OfflineMin` / `OfflineMax` (written: `add-fn --min-offline-codes /
  --max-offline-codes`, when 0 ≤ min ≤ max ≤ 2000). Tax numbers are shown by their last 4 digits.
  **Hard rule:** under the WebCheck folder the kit opens only `settings.ini`, `ospus.ini` and
  `Logo\ChekFooterSection.ini` — never `DB\`, `Keys\`, `Lic\`, `Backup\`, never a key password;
  a value whose name contains `pass` is dropped while parsing. One guard,
  `Resolve-WebCheckFile`, sits on every read and refuses any other path (`..` tricks, absolute
  paths, streams). `PRRO_WEBCHECK_DIR` points the kit at another folder (tests only).
- **Cashiers, keys, passwords**: taken by the kit's separate import program (the gateway core
  reads no other program's data), `prro-webcheck-import.exe --gateway <kit>\prro.exe --config
  prro.toml --fn <test register> --webcheck-dir <WebCheck folder> --webcheck-fn <chosen
  register> [--dry-run]`, only for the chosen registers; it reads only
  `DB\<chosen register>.db` and calls `prro.exe admin add-operator --if-absent --outcome-codes`
  per cashier, the password on its stdin (`windows/webcheck-import/README.md`). The summary
  shows its `--dry-run` (names, last 4 digits, what the gateway checked) — run against a scratch
  config and database in `%TEMP%` (migrate + add-fn there), deleted at once; the data folder is
  not touched. No `prro-webcheck-import.exe` in the kit, a gateway build without `add-operator
  --outcome-codes` (its `--help` does not name it), WebCheck unreadable, the chosen register
  missing from `settings.ini`, or the dry run fails → the old questions (RNOKPP, name, key path,
  OperatorID) and `add-operator`, said plainly. The real import failing after the confirmation →
  the same questions for that register, then `add-operator`. `PRRO_RIG_IMPORT_EXE` points the
  kit at another import program (tests only).
- **Answers file** `gateway-answers.json` beside `rehearsal.ps1` — the gateway's own side; never
  committed (`.gitignore`), sample with invented numbers: `gateway-answers.example.json`;
  `build.sh` copies `$GATEWAY_ANSWERS` into the kit, `setup.ps1` copies it to the install folder:

  ```json
  { "schema_version": 1,
    "registers": [ { "webcheck_fn": "4000000001",   // the chosen WebCheck register (required)
                     "gateway_fn":  "4000000101",   // our TEST register (required)
                     "tax_number":  "",             // optional; default: that register's TIN in WebCheck
                     "port":        18080 } ],      // optional; default 18080, 18081, …
    "emergency_regime": false }     // optional; true = martial law / state of emergency:
                                    // lift the 36 h / 168 h offline limits (default false)
  ```

  `emergency_regime` is written into the gateway's `[offline]` section and shown in the summary.
  Without the answers file one question asks it (Y = lift; Enter or end of input = no).
  The regime lifts only the time limits — offline codes stay mandatory.

  Three more optional answers. `telemetry_url` (default `https://telemetry.omela.pp.ua`; `""` =
  no `[telemetry]` section): the collector's address; nothing is sent until consent is given on
  the admin page «Шлюз». `telemetry_enrollment_key` (no default; letters, digits, `_`, `-`): the
  key the collector issued, written as `[telemetry] enrollment_key` and never printed — the summary
  says only whether it is set. `updates_manifest_url` (default
  `https://updates.omela.pp.ua/gateway/windows-x64/manifest.json`; `""` = no `[updates]`): written
  with `enabled = false` always — the kit never turns updates on. Both addresses must be `https://`.
  `telemetry_consent` (`0` default — consent is given by hand on «Шлюз»; `1` / `2` — needs
  `telemetry_url`): at the end of set-up the kit gives that level through `prro.exe admin telemetry
  --level N`, the same audited switch as the admin page.

  An empty `registers` list = nothing chosen: no writes, no gateway call. Without the file the
  script lists WebCheck's registers and asks which (numbers or list positions; Enter = none),
  then a test register per chosen one; without WebCheck — the questions of before.
- **Refusals**: a gateway register that WebCheck lists (production or test) is refused before
  anything is written or called. So is a register's listener port that another program holds on
  127.0.0.1 (set-up, `gateway-add-register`, `gateway-service-on`): the cash-register software
  calls that port, so it is never moved; a re-run over this gateway's own installation is decided
  before the probe. `PRRO_RIG_FREE_PORTS` (comma-separated) skips the probe for those ports — tests only.
- **Summary**: chosen and not-chosen registers apart ("не обрані — не чіпаємо"), the gateway
  side, the cashiers ("Касири та ключі — з WebCheck …; паролі на екран не виводяться"), what is
  written where. `-DryRun` stops there; `-Yes` skips the `Y` (tests, `kit-service-smoke.ps1`).

## Test or production (`rig-mode.ps1`)

This kit is a test one. `kit-mode.txt` beside the scripts (`test` / `production`, written only by
`../installer/build.sh --mode`; no file = test) makes it a production one: then `GatewayInstall` writes the
production tax service's address, and `GatewaySetup`, `GatewayAddRegister`, `MirrorStart` and `AutostartOn`
refuse. A gateway of the other mode already on the PC is a refusal: `docs/operations/windows-installer.md`,
«Тестовий і бойовий комплект».

## Windows protections (`rig-trust.ps1`)

The kit's programs are not code-signed. `setup.ps1` first prints three lines, in `-DryRun` too
and without Administrator rights: Smart App Control (`HKLM\SYSTEM\CurrentControlSet\Control\CI\Policy`
`VerifiedAndReputablePolicyState`: 1 → stop before any change, 2 → warning, 0 / absent → ok),
Defender (`Get-MpComputerStatus`, guarded; passive mode or disabled = another antivirus → no
exclusions), and how many kit files carry a `Zone.Identifier` stream. On install, if Defender is
the active antivirus: `Add-MpPreference -ExclusionPath` for the install folder,
`%ProgramData%\PrroWebCheckRig` and `%ProgramData%\PrroWebCheckTee` only (never WebCheck, never
a drive root or a broad folder, no process or extension exclusions; exclusions already present
and not ours are left alone), recorded in `%ProgramData%\PrroWebCheckRig\defender-exclusions.json`;
a refused add (policy) is a warning. Then `Unblock-File` on the copied files. `uninstall` removes
exactly the recorded exclusions. `PRRO_KIT_FAKE_READINGS` (JSON) fakes the two readings — tests
only.

**The gateway folder.** `gateway-service-on` (the service runs as LocalSystem) closes
`%ProgramData%\PrroWebCheckRig\gateway` — ledger, protected store with the cashiers' key
passwords, logs — before installing the service: owner Administrators, inheritance off, full
control for `S-1-5-18` and `S-1-5-32-544` only, everything inside reset to inherit just that
(`icacls … /setowner`, `/reset /T`, `/inheritance:r /grant:r`; the description is the pure
`Get-GatewayDirAclSpec`, `-DryRun` prints the commands). Not touched: `PrroWebCheckTee` (1C
writes there as the user), `rehearsal.settings.json` and `mirror\` (the mirror runs as the
logged-in user, at logon with autostart: it reads the settings and the spool, writes `mirror\`,
talks to the gateway over HTTP — nothing in `gateway\`). `gateway-service-off` and `uninstall`
leave the data and its rights as they are. Afterwards `gateway-start` and `gateway-add-register`
from an ordinary user refuse with "шлюз встановлено службою; консольний запуск — лише від
адміністратора" (`gateway-setup` refuses as already set up). `rehearsal-status` and `status`
print who has access.

**Where the programs and the data come from.** The actions that hand a program to the system or to
every user's session (`GatewayInstall`, `GatewayServiceOn`, `PrintServiceOn`, `AnswerServiceOn`,
`PrintSessionOn`) refuse a kit that is not under `Program Files` (`Get-KitPlaceRefusal`): install it
with `setup.cmd` first. `PRRO_RIG_ANY_FOLDER` skips it — tests only; `-DryRun` does not ask. And
`GatewayInstall` (the installer already before it changes anything) refuses a data folder, its
`gateway` or its `prro.toml` that is owned by anybody but SYSTEM, Administrators or the
administrator who installs (`Get-DataOwnerRefusal`): any user can make a folder in `ProgramData`.
The refusal gives the `icacls … /setowner` command. A folder that an ordinary user's
`gateway-setup.cmd` made is refused too; `gateway-service-on` takes it as before.

## Tests

`windows/setup/tests/gateway-setup-tests.ps1` and `windows/setup/tests/kit-trust-tests.ps1`:
self-contained, ASCII, Windows PowerShell 5.1 and pwsh, a fake WebCheck folder (cp1251
`settings.ini` with three registers), a `.cmd` stub for `prro.exe`, injected SAC / Defender
readings and fake Defender operations; never the real `%ProgramData%\WebCheck`, registry or
Defender. CI runs both in `windows-smoke` before the gateway build, and with them
`windows/setup/tests/installer-tests.ps1` (the refusals of `../installer/installer.ps1`: pure functions).
`windows/setup/tests/answer-mode-tests.ps1` (the decisions of **The gateway instead of WebCheck**
and the print service's address and firewall rule, `rig-print.ps1`; pure functions, invented data)
runs in `webcheck-tee` with the tee's own script tests.

The gateway in the kit is for the rehearsal only: `gateway-setup.cmd` hard-codes
`--fiscal-mode test` and the demo DPS endpoint. It also always writes, with no question,
`[offline] auto_replenish_codes = true` (`auto_replenish_min_free = 50`, `auto_replenish_batch = 500`;
a register with its own min / max from WebCheck uses those; the same is the gateway's default when
the lines are absent) — the register asks DPS for offline
codes by itself while online with an opened shift — and `[supervisor.dps] command_url`, DPS's
read-only command API (the registers a key may work with, for "Заповнити з ДПС" on the admin
page's "Нова каса"). The admin page is on (`[admin_ui] enabled = true`) at `127.0.0.1:8443`, or the
next port up to 8452 that is free at set-up time (none free → set-up refuses before writing
anything); the summary shows its address and the factory PIN 2101, which the page asks to change
at the first sign-in. Rehearsal data lives in
`%ProgramData%\PrroWebCheckRig` (`PRRO_RIG_DATA` overrides it; `PRRO_WEBCHECK_TEE_SPOOL`
overrides where the mirror reads the recording — both used by the check below).

One register = one gateway. A register another gateway instance has already issued documents
on must not be set up here from scratch (its numbering and chain live in that instance's
database). It is MOVED instead: stop that instance for good, copy its two database files into
`%ProgramData%\PrroWebCheckRig\gateway\var`, write `prro.toml` and `rehearsal.settings.json`
by hand (the shapes `gateway-setup.cmd` writes), and run `prro.exe admin
set-operator-key-path` with the key's Windows path (FIRST_RUN_RUNBOOK.md, 2c). Not scripted in
the kit and not driven on Windows.

The service scripts are run on a Windows runner with Administrator rights in CI
(`scripts/windows/kit-service-smoke.ps1`, Windows PowerShell 5.1, files re-encoded as
`build.sh` does): setup → service on → the gateway answers → `gateway-start` refused → status
→ service off → the data still there. **Not verified:** the two `.cmd` wrappers with a real UAC
prompt on a register PC. An elevated window does not inherit a `PRRO_RIG_DATA` set in a
console; the default data folder needs nothing.

Verified on Windows 11 (2026-12-06): `setup.ps1 -DryRun` in a 64-bit and a 32-bit PowerShell
(install folder resolves to the real `Program Files` in both), the refusal of a real run
without Administrator rights. **Not verified:** a real run — `setup.cmd` with the UAC prompt,
the copy, `install.ps1`, and `uninstall.cmd`.

**Not verified on a real register PC (2026-12-15):** `settings.ini` of a real WebCheck install
(the `[Fns]` / `[Fn]` layout and `FiscalMode` values are as briefed, not observed),
`prro-webcheck-import.exe` with the real `prro.exe` (the kit's tests stub both; the tool's own
tests use a stand-in gateway program), the summary's scratch preview with the real `prro.exe`, Smart App Control ON, a third-party
antivirus, a policy-managed Defender, the `icacls` sequence outside CI's runner, the console
refusal for an ordinary user after the folder is closed.

Rehearsal scripts driven on Windows 11 (2026-12-07) in a scratch data folder with an invented
two-call recording and a register with no operator: setup → refusal of a second setup → status
→ gateway start → refusal of a second start → mirror follow (both calls journaled, `diverged`:
the gateway has no operator to sign with) → journal counts → autostart on (file content
checked) → autostart off (file gone). **Not verified:** `gateway-setup.cmd` with a real key
(the password prompt through the wrapper), anything that reaches DPS from the Windows build,
the autostart at an actual sign-in, Ctrl+C in the two windows.
