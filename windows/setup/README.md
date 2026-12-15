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
```

| In the kit | |
|---|---|
| `setup.cmd` → `setup.ps1` | 1C closed? → `smoke.ps1` → copy to `%ProgramFiles%\PrroWebCheckRig` → `install.ps1` → `status.ps1`. `setup.ps1 -DryRun` looks only. |
| `uninstall.cmd`, `status.cmd` | the tee's own scripts, with elevation where needed |
| `summary.cmd PROD=TEST` | `prro-webcheck-mirror translate --summary` over every recorded day — counts only |
| `gateway-setup.cmd` | `rehearsal.ps1 -Action GatewaySetup`: asks the numbers, writes `prro.toml` (demo DPS, the listener) and `rehearsal.settings.json`, then `prro.exe migrate`, `admin add-fn --fiscal-mode test`, `admin add-operator` (the gateway prompts for the key password). Refuses to run over an existing setup. |
| `gateway-start.cmd`, `mirror-start.cmd` | the gateway (`serve`, output to `gateway\serve.log`) and the mirror (`run --follow --include-refused`) — one console window each, Ctrl+C to stop |
| `autostart-on.cmd`, `autostart-off.cmd` | a `.cmd` in the user's Startup folder that starts both at sign-in; no service, no scheduled task, no Administrator rights |
| `gateway-service-on.cmd`, `gateway-service-off.cmd` | the gateway as a Windows service (`prro.exe service install … --name PrroRehearsalGateway`, then `Start-Service`; `service uninstall`). Ask for Administrator rights themselves. With the service installed `gateway-start.cmd` refuses, the autostart entry starts the mirror only, and the status names the service. See `docs/operations/WINDOWS_SERVICE.md`. |
| `journal.cmd`, `rehearsal-status.cmd` | counts of the comparison journal; what is set up and running |
| `reconcile.cmd [--date YYYY-MM-DD \| --last] [WEBCHECK=TEST]` | `rehearsal.ps1 -Action Reconcile`: `prro-webcheck-mirror reconcile` for the pair (or every pair of the mapping) with the mapping's ports, the comparison journal and the spool — each shift's Z, WebCheck's beside the gateway's, `EQUAL` / `DIFFERS (n lines)`; numbers only. Checked by `tests/reconcile-tests.ps1` (Windows PowerShell 5.1, a stub mirror) |
| `maria-tap-on.cmd` | `maria-tap.ps1 -Action On`: asks the Maria-304's address, copies the tap (`windows/maria304-tap`) to `%ProgramFiles%\PrroMaria304Tap`, closes its spool folder to all but SYSTEM and Administrators, installs and starts it as the Windows service `PrroMaria304Tap` on `127.0.0.1:9104`; over an installed one: stop, replace the program, start |
| `maria-tap-off.cmd` | `maria-tap.ps1 -Action Off`: stops and removes the tap's service and its program folder (refused while 1C is connected through it — put 1C's old connection string back first); the spool stays |
| `maria-tap-status.cmd` | `maria-tap.ps1 -Action Status`: the tap's service and what its heartbeat says (the three ask for Administrator rights themselves, from the script) |
| `README.txt` | the operator's instructions (Russian) |

The kit's `.ps1` files and `README.txt` are written with a UTF-8 byte-order mark and CRLF by
`build.sh`: Windows PowerShell 5.1 reads a script without the mark as ANSI and would garble the
Russian messages. The sources here have neither.

The gateway in the kit is for the rehearsal only: `gateway-setup.cmd` hard-codes
`--fiscal-mode test` and the demo DPS endpoint. Rehearsal data lives in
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

Rehearsal scripts driven on Windows 11 (2026-12-07) in a scratch data folder with an invented
two-call recording and a register with no operator: setup → refusal of a second setup → status
→ gateway start → refusal of a second start → mirror follow (both calls journaled, `diverged`:
the gateway has no operator to sign with) → journal counts → autostart on (file content
checked) → autostart off (file gone). **Not verified:** `gateway-setup.cmd` with a real key
(the password prompt through the wrapper), anything that reaches DPS from the Windows build,
the autostart at an actual sign-in, Ctrl+C in the two windows.
