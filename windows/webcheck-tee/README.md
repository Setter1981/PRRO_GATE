# WebCheck tee

Two COM classes that 1C creates **instead of** WebCheck's own — one for each way 1C can reach
WebCheck:

| 1C does | WebCheck's ProgID | The tee's class |
|---|---|---|
| `Новый COMОбъект("WebCheck.ClassFiscal")` | `WebCheck.ClassFiscal` | `ClassFiscalTee` |
| equipment driver ("подключаемое оборудование") | `AddIn.vk_WebCheck` | `VkWebCheckTee` |

Every call is passed to the real WebCheck unchanged, its answer is returned unchanged, and one
line describing the call is appended to a spool file. The register keeps working on WebCheck exactly as before; the spool
is what the gateway-side mirror reads to replay the same day on the test fiscal number.

```
1C ──► tee (either class) ──► the real WebCheck class ──► DPS            (production, untouched)
                    │
                    └─► %ProgramData%\PrroWebCheckTee\spool\calls-YYYYMMDD.jsonl
                                        │
                                        └─► mirror ─► local gateway (test FN)   (not in this folder)
```

The tee does not talk to the gateway, to DPS or to the network. It only writes that file.

## What it guarantees

| | |
|---|---|
| Pass-through | `ClassFiscalTee`: all 55 public methods of `ClassFiscal` (WebCheck 6.0.8) and its two public fields — same names, parameters, defaults. `VkWebCheckTee`: all 19 methods of the two 1C add-in interfaces (`IInitDone`, `ILanguageExtender`), by-ref results included. |
| WebCheck's answer wins | Return values and exceptions reach 1C as WebCheck produced them. |
| Recording cannot break a call | Disk full, locked file, missing folder: the call is already answered and stays so. The only cost is time: one file append with a flush per call; if another 1C process holds the spool, at most 2 s, after which the line is dropped. The heartbeat (below) adds no I/O to a call at all. |
| No calls of its own | `StatusBarXML()` **consumes** the pending Z/X report inside WebCheck, so the tee never "peeks". It records only the calls 1C makes. |
| No key password on disk | Any XML attribute or element whose **name** contains `pass` (any case: `keypass`, `KeyPass`, `KEYPASS`, `Pass`, `ePass`, `password`…) is written as `***` — in every argument of every method and in return values. `WriteSettingsINI(fn, name, value)` drops the value when the name contains `pass`. The add-in gets the password as a setting, `SetP("keypass", value)`: in add-in calls a short parameter that names a password hides the parameter after it. WebCheck itself still receives the real password. |
| No fallback | If the real WebCheck cannot be created, creating the tee fails — 1C sees "object could not be created", as if WebCheck were missing. The tee never answers in WebCheck's place. |

## What is in the spool

One JSON object per line, UTF-8, one file per day:

```json
{"v":1,"ts":"2026-12-07T10:30:15.1230000+02:00","pid":4242,"n":7,"verb":"FiscalReceipt",
 "args":["<check fn=\"4000000001\" …>"],"ret":"true","error":null,"elapsed_ms":412}
```

`n` increases by one per call within one 1C process; `ret` is `"true"` / `"false"` / the returned
string, or `null` when the method threw (then `error` is `Type: message`).

Calls through the add-in are recorded as `AddIn.Call` (and `AddIn.SetProp` for a property
write). `args` is the method number, the name 1C looked it up by (if it did), then the
parameters; `out` — present only on these lines — is the parameters as the add-in left them:

```json
{"v":1,"ts":"…","pid":4242,"n":8,"verb":"AddIn.Call",
 "args":["5","OpenShift","dev-1","<InputParameters><Parameters CashierVATIN=\"3123456789\"/></InputParameters>","","0","0"],
 "out":["4000000001","<inputparameters><parameters fn='4000000001' operatorid='3123456789'/></inputparameters>","<OutputParameters…/>","0","0"],
 "ret":"true","error":null,"elapsed_ms":95}
```

For the fiscal methods the add-in writes back the very XML it handed to `ClassFiscal`
(`vk_WebCheck.cs`: `OpenShift` / `CloseShift` / `CashInOutcome` into parameter 1, `ProcessCheck`
into parameter 2) — which is why the mirror needs no second translator for this path.

**The spool holds real receipts** (goods, sums, the fiscal number, cashier names). It stays on
the register PC. Do not copy it into this repository, a ticket or a chat.

## Heartbeat

Beside the spool the tee keeps `%ProgramData%\PrroWebCheckTee\companions\webcheck-tee.heartbeat.json`
(`PRRO_WEBCHECK_TEE_COMPANIONS` overrides the folder, as `PRRO_WEBCHECK_TEE_SPOOL` does the
spool's): that it is loaded, what it has forwarded, the newest 20 errors, and what it is loaded
in. The gateway's telemetry reads it; the file contract is
[`docs/operations/companion-heartbeat.md`](../../docs/operations/companion-heartbeat.md).

**How it stays out of 1C's way.** On 1C's thread the tee only adds to counters in memory. The
file is written by a timer on a .NET pool thread: at the first call, every 30 s, and about a
second after an error (never more than once a second). So a slow or failing disk costs a fiscal
call nothing, and an idle register still shows it is alive. Every step catches everything — the
timer's callback included, since an exception escaping a pool thread would end 1C's process.
1C may create and release the tee object per call: the DLL stays loaded in 1C's CLR (an assembly
is never unloaded from it), so there is one timer per 1C process. What the tee is loaded in (the
executable and its version — 1C's platform version —, bitness, CLR, Windows name and build) is
gathered once, on the timer's thread. The file is replaced whole (a temporary file in the same
folder, then `File.Replace`).

The tee lives and dies with 1C: while 1C is closed its heartbeat goes stale — that is normal
outside working hours. With several 1C processes on one PC the file shows whichever wrote last.

| Counter | |
|---|---|
| `calls_forwarded`, `calls_forwarded.<verb>` | Calls passed to the real WebCheck, in total and by method. |
| `webcheck_threw` | Calls the real WebCheck threw on. |
| `webcheck_not_found` | Times the real WebCheck could not be created. |
| `objects_created` | Tee objects 1C created. |
| `spool_lines_written`, `spool_write_failures` | Spool appends that worked / failed. |
| `heartbeat_write_failures` | Failed writes of the heartbeat file. |

| Error kind | |
|---|---|
| `webcheck_not_found` | The real WebCheck could not be created — 1C got "object could not be created". |
| `webcheck_threw` | The real WebCheck threw on a call (method, type, message). |
| `spool_write_failed` | A call could not be appended to the spool. |
| `heartbeat_write_failed` | The heartbeat file could not be written (recorded once per run of failures). |

An error's text can carry what WebCheck said and file paths; the gateway forwards it only under
the operator's extended-diagnostics consent. `status.ps1` prints a summary of every heartbeat in
the folder (alive / stale / stopped, host, counters, the last five errors).

## Build

Needs only a .NET SDK (8 or newer) — Windows, Linux or WSL; no Visual Studio:

```
dotnet build -c Release windows/webcheck-tee/src
```

Output: `windows/webcheck-tee/src/bin/Release/net461/PrroWebCheckTee.dll` (.NET Framework 4.6.1,
AnyCPU — the framework WebCheck itself targets), and the same sources for an old Windows in
`…/net40/PrroWebCheckTee.dll` (see **Old Windows** below).

**Which build.** `BuildIdentity.targets` (imported by both projects) puts the build's identity
in the assembly's informational version — the DLL's *product version* in Explorer's file
properties, and the heartbeat's `version`: `0.2.0+16706dfe` (the first 8 hex digits of the
commit), `.dirty` after it when the sources had uncommitted changes, `0.2.0+unknown` when built
without git or outside a checkout (the build does not fail then). The format every site tool
shares (`windows/maria304-tap/build.rs`). On the PC: `(Get-Item PrroWebCheckTee.dll).VersionInfo.ProductVersion`.

Tests (any OS):

```
dotnet test windows/webcheck-tee/tests
dotnet test windows/webcheck-tee/tests -p:TeeNet40=true
python3 windows/webcheck-tee/tools/generate_forwarders.py --check
```

The second run compiles the sources as the net40 DLL has them (`src/Net40Compat.cs` in place of
two .NET 4.5 APIs) — still on .NET 8.

The forwarding methods and the tests' stand-in WebCheck are generated from
`tools/classfiscal_methods.txt` — our own list of the interface's public methods (name, return
type, parameters). After a WebCheck update: bring the list in line with the new version's
methods, run the generator without `--check`, rebuild.

## On the register PC

Copy into one folder: `PrroWebCheckTee.dll`, `smoke.ps1`, `install.ps1`, `status.ps1`,
`uninstall.ps1`. Keep the folder — the registration points at the DLL where it lies. On Windows
Vista, or wherever the .NET version is unknown, the DLL is the `net40` one (**Old Windows**).

1. **Check without installing** (no Administrator, changes nothing):

   ```
   powershell -ExecutionPolicy Bypass -File smoke.ps1
   powershell -ExecutionPolicy Bypass -File install.ps1 -DryRun
   ```

   `smoke.ps1` must end with `Smoke passed`. The dry run must print the real WebCheck class
   and what it would do.

2. **Install** — close 1C, then as Administrator:

   ```
   powershell -ExecutionPolicy Bypass -File install.ps1
   ```

   For each of the two ProgIDs registered on the PC it records WebCheck's CLSID, registers the
   tee, and — last — points the ProgID at the tee. A `.reg` backup of each ProgID key is
   written to `%ProgramData%\PrroWebCheckTee`.

3. **First call** — start 1C and do something harmless that reaches WebCheck (open the
   register form / request the status). Then:

   ```
   powershell -ExecutionPolicy Bypass -File status.ps1
   ```

   It must show `-> the TEE` for both ProgIDs and a `calls-YYYYMMDD.jsonl` with at least one
   call. Which verbs appear tells which way this 1C goes: plain names (`FiscalReceipt`,
   `StatusBarXML`) = COM object; `AddIn.Call` = equipment driver.

4. **Remove** — close 1C, as Administrator:

   ```
   powershell -ExecutionPolicy Bypass -File uninstall.ps1
   ```

   The ProgID is given back to WebCheck first, before anything else. The spool is left in place.

### If something is off

| What you see | What it means | What to do |
|---|---|---|
| 1C cannot create the WebCheck object after install | The tee could not create the real WebCheck through COM (this step is **not verified** — see below) | `uninstall.ps1`; 1C works on WebCheck directly again. Send the error text. |
| 1C works, but no spool file appears | 1C goes through neither of the two ProgIDs — most likely the server variant `WebCheckServer.ClassFiscal`, or the add-in loaded straight from its DLL file | `uninstall.ps1`. The tee does not cover those. Send what `status.ps1` prints. |
| `status.ps1` shows `(WebCheck directly)` after it showed the tee | A WebCheck update re-registered its ProgID | Nothing is broken — recording stopped. Re-run `install.ps1` (after regenerating if the WebCheck version changed). |
| `install.ps1` refuses: registered per-user | `WebCheck.ClassFiscal` also exists under `HKCU` and would shadow the tee | Not handled; send the output. |

## Old Windows (Vista / 7)

**The DLL:** `bin/Release/net40/PrroWebCheckTee.dll` — the same sources built for .NET Framework
4.0, so it runs on any .NET Framework 4.x, the 4.0 Client Profile included. Same file name,
classes and CLSIDs as the net461 one: put ONE of them next to the scripts. `install.ps1` prints
`[PrroWebCheckTee (net40)]` for it. (The net461 DLL calls `Array.Empty`, so it needs .NET 4.6 or
later — newest on Vista is 4.6, often older or absent.)

What differs inside, `src/Net40Compat.cs`: .NET 4.0 lacks `Volatile` (the heartbeat's timer flags —
replaced by a full memory barrier, stronger) and `ExceptionDispatchInfo` (rethrowing WebCheck's
exception). WebCheck's exception still reaches 1C as the same object — type, message, HResult and
`Source`, which is what COM passes on; only its .NET stack trace starts at the tee.

**Which .NET is on the PC** (cmd or PowerShell, nothing changed):

```
reg query "HKLM\SOFTWARE\Microsoft\NET Framework Setup\NDP\v4" /s
```

No `v4` key: no .NET 4 — the tee cannot run there at all. `Full` (or only `Client`) without a
`Release` value: 4.0. `Release` (a number): ≥ 378389 = 4.5, ≥ 393295 = 4.6, ≥ 394254 = 4.6.1.

**The scripts under PowerShell 2.0** (the newest for Vista; it runs on .NET 2.0):

| | |
|---|---|
| `install.ps1`, `uninstall.ps1`, `status.ps1` | Work on 32-bit Windows (one registry view). Refuse 64-bit Windows under PowerShell 2.0, changing nothing. regasm is `%WINDIR%\Microsoft.NET\Framework\v4.0.30319\regasm.exe` — any 4.x. |
| `status.ps1` heartbeats | Shown as "unreadable" on 2.0 (no `ConvertFrom-Json`). Open `%ProgramData%\PrroWebCheckTee\companions\webcheck-tee.heartbeat.json` in Notepad. |
| `smoke.ps1` | Cannot run on 2.0 (cannot load a .NET 4 DLL) and says so. Run it with the same net40 DLL on any PC with PowerShell 3.0+; on the old PC use `install.ps1 -DryRun`. |

**Verified (2026-12-17):** the net40 DLL builds, warnings as errors; it references only
`mscorlib 4.0.0.0` and `System 4.0.0.0`, and every type and member it uses is in the .NET 4.0
reference assemblies, Client Profile too (read from the DLL's metadata). The net461 DLL is byte for
byte what it was. The 48 tests pass with `-p:TeeNet40=true`; breaking either stand-in turns them
red. The scripts parse in Windows PowerShell 5.1, their new checks were run in 64- and 32-bit 5.1,
and the .NET calls they keep exist in the .NET 2.0 reference assemblies.

**Not verified — nobody has run this on Vista:** the net40 DLL has never been loaded by any .NET
Framework (built and inspected only); nothing ran under .NET 4.0 or PowerShell 2.0; `reg export
/reg:32` (install's backup) on Vista — if it fails, install stops before any ProgID changes. That
1C does not see the stack-trace difference is inferred from what COM passes on, not tested.

## Verified / not verified

Verified (2026-12-06):

- 41 unit tests on Linux against the **same source files** as the DLL: every method reaches the
  real object with its arguments and returns its answer; the method list equals the real
  class's; exceptions pass through as the same object; an unwritable spool changes nothing for
  the caller; two writers do not tear lines; the password reaches WebCheck but not the spool.
  For the add-in class the stand-in declares its own copies of the two interfaces, as WebCheck
  does, so finding them by IID is what is tested. Fourteen deliberate breakages of the tee each
  turned these tests red.
- `smoke.ps1` on Windows 11, .NET Framework 4.8, in a 64-bit and a 32-bit process, both
  classes (22 checks): the built DLL loads, forwards, records, redacts.
- `install.ps1 -DryRun` and `status.ps1` on a PC with WebCheck installed: both ProgIDs and their
  real CLSIDs are found in both registry views; nothing was changed.

Heartbeat (2026-12-11):

- 7 more tests (48 in all), Linux: the file's shape and counts by verb; a spool failure shows up
  as an error while the call is answered as ever; a heartbeat folder that cannot be written
  changes nothing for the caller (with the timer callback's catch removed this test goes red);
  the newest 20 errors; a missing real WebCheck recorded; the timer writing by itself and soon
  after an error. The net461 DLL builds.
- `status.ps1`'s heartbeat summary run in Windows PowerShell 5.1 (strict mode) on sample files.
- **Not verified:** the heartbeat inside a real 1C process — the timer, `MainModule` and the
  registry read of the Windows version there; `File.Replace` racing a reader on Windows.

Build identity (2026-12-18): **not built and not tested at all** — the build server has no .NET
SDK. `BuildIdentity.targets`, the heartbeat's reading of the informational version and its test
were written against the SDK's documented targets and the .NET 4.0 API, unrun. CI (`dotnet build`
of both frameworks, the tests twice) is the first check; on a PC, the DLL's product version.

**Not verified** — has never been run:

- `install.ps1` without `-DryRun`, and `uninstall.ps1` (they need Administrator and change the
  registry of a PC with a working WebCheck).
- The tee creating the real WebCheck by CLSID inside 1C; 1C calling `ClassFiscalTee` through
  `IDispatch` (late binding, optional parameters); 1C calling `VkWebCheckTee` through the two
  add-in interfaces (COM marshalling of the by-ref parameter array).
- Any real day of work through the tee.
