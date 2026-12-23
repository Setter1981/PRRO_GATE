# WebCheck tee

Four COM classes that 1C creates **instead of** WebCheck's own — one for each way 1C can reach
WebCheck:

| 1C does | WebCheck's ProgID | The tee's class |
|---|---|---|
| `Новый COMОбъект("WebCheck.ClassFiscal")` | `WebCheck.ClassFiscal` | `ClassFiscalTee` |
| equipment driver ("подключаемое оборудование") | `AddIn.vk_WebCheck` | `VkWebCheckTee` |
| the **server variant** as a COM object | `WebCheckServer.ClassFiscal` | `ClassFiscalServerTee` |
| the server variant as an equipment driver | `AddIn.vk_WebCheckServer` | `VkWebCheckServerTee` |

The server variant is a separate library shipped beside WebCheck (its own version is unknown to
us; ours is the one beside 6.0.8). On a site PC 1C 8 went through it.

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

**One of the four, `VkWebCheckTee`, has a second mode**, `answer`: the calls are then answered from
the gateway and WebCheck is not there at all — **Answering instead of WebCheck** below. Without
that setting nothing of it runs, and everything else on this page is about the tee.

## What it guarantees

| | |
|---|---|
| Pass-through | `ClassFiscalTee`: all 55 public methods of `ClassFiscal` (WebCheck 6.0.8) and its two public fields — same names, parameters, defaults. `VkWebCheckTee`: all 19 methods of the two 1C add-in interfaces (`IInitDone`, `ILanguageExtender`), by-ref results included. `ClassFiscalServerTee`: all 31 public methods of `WebCheckServer.ClassFiscal` (it has no fields or properties), the five `…EX` methods' `ref string` result included. `VkWebCheckServerTee`: `VkWebCheckTee` itself (it derives from it) under its own CLSID. |
| WebCheck's answer wins | Return values and exceptions reach 1C as WebCheck produced them. |
| Recording cannot break a call | Disk full, locked file, missing folder: the call is already answered and stays so. The only cost is time: one file append with a flush per call; if another 1C process holds the spool, at most 2 s, after which the line is dropped. The heartbeat (below) adds no I/O to a call at all. |
| No calls of its own | `StatusBarXML()` **consumes** the pending Z/X report inside WebCheck, so the tee never "peeks" — nor at the server class's `StatusBarXML(fn)`. It records only the calls 1C makes. |
| No key password on disk | Any XML attribute or element whose **name** contains `pass` (any case: `keypass`, `KeyPass`, `KEYPASS`, `Pass`, `ePass`, `password`…) is written as `***` — in every argument of every method, in return values and in the `out` of a by-ref result. `WriteSettingsINI(fn, name, value)` drops the value when the name contains `pass` (the rule goes by the method's name: `Server.WriteSettingsINI` too, should the server class ever get one). The add-in gets the password as a setting, `SetP("keypass", value)`: in add-in calls (`AddIn.…`, the server add-in's `AddIn.Server.…` included) a short parameter that names a password hides the parameter after it. WebCheck itself still receives the real password. |
| No fallback | If the real WebCheck cannot be created, creating the tee fails — 1C sees "object could not be created", as if WebCheck were missing. The tee never answers in WebCheck's place. |

## What is in the spool

One JSON object per line, UTF-8, one file per day:

```json
{"v":1,"ts":"2026-12-07T10:30:15.1230000+02:00","pid":4242,"n":7,"verb":"FiscalReceipt",
 "args":["<check fn=\"4000000001\" …>"],"ret":"true","error":null,"elapsed_ms":412,"ts_session":1}
```

`n` increases by one per call within one 1C process; `ret` is `"true"` / `"false"` / the returned
string, or `null` when the method threw (then `error` is `Type: message`). `ts_session` is the
Windows session of the 1C process: on a terminal server the cashiers' 1C processes write into one
file, and a `pid` says which process a line is from but, later on, not whose session that was (and
Windows gives the number out again). A reader that does not know the field skips it; lines written
before it was added have none.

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

**The server variant** is recorded under its **own** verbs, so that nothing reading the spool
takes its calls for the client's:

| Entry | Verb |
|---|---|
| `WebCheckServer.ClassFiscal`, method `X` | `Server.X` — `Server.FiscalReceipt`, `Server.StatusBarXML`, … |
| `AddIn.vk_WebCheckServer` | `AddIn.Server.Call`, `AddIn.Server.SetProp` — the same layout as `AddIn.Call` / `AddIn.SetProp` |

A server method without a `ref` parameter is recorded as a client one (no `out`; `StatusBarXML`
here has its argument in `args`). A `…EX` method hands its result back through a `ref string`:
`args` is what went in — the `ref` one's incoming value too — and `out` is **every** parameter as
it is after the call, in order (the `AddIn.Call` convention):

```json
{"v":1,"ts":"…","pid":4242,"n":9,"verb":"Server.GetCheckEX",
 "args":["<InputParameters><Parameters fn='4000000001' …/></InputParameters>",""],
 "out":["<InputParameters><Parameters fn='4000000001' …/></InputParameters>","<check …/>"],
 "ret":"true","error":null,"elapsed_ms":120}
```

When the call threw there is no `out`, and 1C's variable is left as 1C passed it. The server
add-in's method **numbers** are recorded, not interpreted here. The mirror translates these
lines as it does the first entrance's, or reports each with a code of its own
([its README](../webcheck-mirror/README.md), "The second entrance").

**The spool holds real receipts** (goods, sums, the fiscal number, cashier names). It stays on
the register PC. Do not copy it into this repository, a ticket or a chat.

## Answering instead of WebCheck (`AddInMode` = `answer`)

```
1C ──► VkWebCheckTee ──► prro-webcheck-mirror answer (this PC) ──► the gateway ──► DPS
              └─► the spool line, as ever: the record of what 1C was answered
```

For a register that no longer uses WebCheck. 1C goes on calling the equipment add-in
`AddIn.vk_WebCheck`; the real one is neither created nor looked for. **Only this entry point**: the
COM object and the server variant's two go to WebCheck in either mode.

On a site PC the kit does all of this (`webcheck-answer-on.cmd`, `-off`, `-status`;
[`docs/operations/webcheck-replacement.md`](../../docs/operations/webcheck-replacement.md)). By hand,
where the tee is installed already: one command, as Administrator, 1C closed, **the shift closed** (WebCheck and the
gateway are two registers; neither knows of a shift opened in the other):

```
powershell -ExecutionPolicy Bypass -File mode.ps1 -Mode answer [-Url http://127.0.0.1:18090]
powershell -ExecutionPolicy Bypass -File mode.ps1 -Mode tee
```

Where it is not, `install.ps1` installs for this mode straight away. Of the four entry points it then
takes over the add-in's only, and writes the mode before it switches the ProgID:

```
powershell -ExecutionPolicy Bypass -File install.ps1 -Mode answer [-Url http://127.0.0.1:18090]
powershell -ExecutionPolicy Bypass -File install.ps1 -Mode answer -WithoutWebCheck
```

| | Going back |
|---|---|
| The tee was in use before | `mode.ps1 -Mode tee` |
| It was not (`InstalledFor` = `answer`) | `uninstall.ps1`: the ProgID is WebCheck's own class again |
| `-WithoutWebCheck` (`AddInNothingBehind` = `1`) | `uninstall.ps1`: the ProgID is removed |

**A PC where WebCheck was never installed** — `-WithoutWebCheck` registers our class under WebCheck's
name with nothing behind it. It goes with `-Mode answer` only: for the tee there is nothing to pass a
call on to, so `install.ps1` refuses it there, and `mode.ps1 -Mode tee` refuses such a PC. It is
refused where any of the four ProgIDs belongs to a WebCheck. A WebCheck installed later takes its
ProgID back; `install.ps1 -Mode answer` run again then records its class and takes the mark away.

What 1C's equipment form is told there (`GetDescription`, `GetVersion`, `GetParameters`): the name
«ПРРО-шлюз», the description «Каса ПРРО: чеки фіскалізує локальний шлюз» and the version, no
company site, our version number instead of WebCheck's, the type `ККТ`, and ONE setting, «ФН» — no
fields for the key's file and password. The device test shows the register, its mode and its shift. The driver to
choose in the form is still the one 1C has for WebCheck. *What a real form makes of it has not been
seen*; one that asks for a driver's file or its site has nothing to be given.

`-DryRun` looks only. `status.ps1` shows the mode and the address. `install.ps1` run again keeps
the mode; `uninstall.ps1` removes it with the other settings and gives the ProgID back to
WebCheck, whichever mode it was in. The service itself, `prro-webcheck-mirror answer`, must run
on the PC ([its README](../webcheck-mirror/README.md), **Answering in WebCheck's place**).

| `HKLM\SOFTWARE\PrroWebCheckTee` | |
|---|---|
| `AddInMode` | `tee` or none: the tee. `answer`. Anything else: 1C cannot create the add-in — a misspelt mode must not sell through the wrong register. |
| `InstalledFor` | `answer`: installed by `-Mode answer` where the tee was not in use. A later `install.ps1` without `-Mode` removes it. |
| `AddInNothingBehind` | `1`: installed by `-WithoutWebCheck`. |
| `AnswerUrl` | `http://127.0.0.1:18090` when there is none. Plain HTTP to this PC only; another address is not called, and every call is false with the reason. |

**What the class answers itself** (`src/AnsweringAddIn.cs`): the extension's name, the 19 methods
with their numbers, both names and parameter counts, that each returns a value, the property
`vkFN` / `вкФН`, and `GetLastError` — the number and text of the last call's error, which the
service names in every answer. Everything else is one request to the service, whose answer becomes
the return value and the parameters. A document whose outcome is not known is false with «Результат
невідомий. Повторіть цей самий чек без змін.»: the same receipt repeated is one receipt. How that
works, what each method answers and what cannot be sold this way is in the service's README.

**When the service does not answer** — not running, silent, an answer that is none: the call is
false, its parameters as 1C passed them, and `GetLastError` is 4, «Шлюз не відповідає». Nothing is
ever thrown into 1C. The register's number set meanwhile is kept and sent before the next call. The
service answers every call within its `--answer-budget-seconds` (120 by default, 300 at most), and
1C's window can stand still that long while a document is being worked on. The class itself gives a
call up after 330 s, the longest budget and 30 s more: only when the service hangs.

**The cashier key's file and password** 1C still sets (`SetParameter` with a name containing
`pass`, `path` or `парол`): answered true, never sent, never written down. Of any other setting
but the register's number only the name is sent and recorded.

**Different from WebCheck, on purpose:** no key is ever asked for or opened by this class;
`Init` keeps nothing of 1C's; the differences in what the methods answer (the check number is the
register's document number, our name and version, no copies of receipts) are the service's.

**The spool in this mode is a record, not work to do.** The documents in it already are the
gateway's. The mirror's `run` finds none of them translatable (the parameters stay as 1C passed
them, without the XML WebCheck used to write back), but do not leave a `run` watching such a PC.

**Several Windows sessions (a terminal server)**

| One for the PC | One per session |
|---|---|
| The COM registration, the mode and the address (HKLM) — every cashier is in the same mode | The 1C process, its add-in objects |
| The spool folder and its day's file (a machine-wide lock keeps lines whole; `ts_session` and `pid` say whose they are) | — |
| The heartbeat file: the last writer's | — |
| The answering service, its state and journal | The print service, when the answering service is given `--print-url-by-session` (else one for the PC) |

A Windows user who may not write into `%ProgramData%\PrroWebCheckTee`, or not into a file another
user created there, is still answered; his lines are lost and counted (`spool_write_failed`). *Not
tried on a terminal server.*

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
| `calls_forwarded`, `calls_forwarded.<verb>` | Calls passed to the real WebCheck, in total and by method (by the spool's verb: `calls_forwarded.Server.FiscalReceipt`, `calls_forwarded.AddIn.Server.Call` for the server entries). |
| `calls_answered`, `calls_answered.<verb>` | Calls answered without WebCheck (`AddInMode` = `answer`); these are not in `calls_forwarded`. |
| `answer_failures` | Of those: times the answering service gave no answer. |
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
| `answer_failed` | The answering service gave no answer and 1C was told false (the exception's type; for a network failure its message). |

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
properties, and the heartbeat's `version`: `0.2.4+16706dfe` (the first 8 hex digits of the
commit), `.dirty` after it when the sources had uncommitted changes, `0.2.4+unknown` when built
without git or outside a checkout (the build does not fail then). The format every site tool
shares (`windows/maria304-tap/build.rs`). On the PC: `(Get-Item PrroWebCheckTee.dll).VersionInfo.ProductVersion`.

Tests (any OS):

```
dotnet test windows/webcheck-tee/tests
dotnet test windows/webcheck-tee/tests -p:TeeNet40=true
python3 windows/webcheck-tee/tools/generate_forwarders.py --check
```

The scripts, on a registry in memory (Windows PowerShell 5.1; nothing on the PC is changed) — each of
the four keeps all it does to the PC in one block, `#region Machine`, which the tests replace:

```
powershell -NoProfile -ExecutionPolicy Bypass -File windows\webcheck-tee\tests\scripts-tests.ps1
```

The second `dotnet test` compiles the sources as the net40 DLL has them (`src/Net40Compat.cs` in place of
two .NET 4.5 APIs) — still on .NET 8.

The forwarding methods and the tests' stand-in WebCheck are generated from
`tools/classfiscal_methods.txt` — our own list of the interface's public methods (name, return
type, parameters) — and those of the server class from `tools/classfiscalserver_methods.txt`
(where a parameter may be `ref string`). After a WebCheck update: bring the lists in line with
the new version's methods, run the generator without `--check`, rebuild.

## On the register PC

Copy into one folder: `PrroWebCheckTee.dll`, `smoke.ps1`, `install.ps1`, `status.ps1`,
`uninstall.ps1`, and `mode.ps1` where the gateway is to answer. Keep the folder — the registration points at the DLL where it lies. On Windows
Vista, or wherever the .NET version is unknown, the DLL is the `net40` one (**Old Windows**).

1. **Check without installing** (no Administrator, changes nothing):

   ```
   powershell -ExecutionPolicy Bypass -File smoke.ps1
   powershell -ExecutionPolicy Bypass -File install.ps1 -DryRun
   ```

   `smoke.ps1` must end with `Smoke passed` (it drives all four classes with stand-ins; it
   writes only into a temporary folder — the heartbeat's timer is kept off, so it leaves no
   heartbeat behind). The dry run must print, for each of the four ProgIDs, either "not
   registered on this PC - skipped" or the real WebCheck class and what it would do in each
   registry view.

2. **Install** — close 1C, then as Administrator:

   ```
   powershell -ExecutionPolicy Bypass -File install.ps1
   ```

   For each of the four ProgIDs registered on the PC it records WebCheck's CLSID, registers the
   tee, and — last — points the ProgID at the tee. **A ProgID that is not registered** (in
   neither registry view) **is skipped** with a line saying so, and the others are installed; only
   when none of the four is registered does the script stop. (A ProgID registered per-user,
   under `HKCU`, stops it before any change — see below.) *Checked by reading the script only*
   (the earlier `-DryRun` runs found both ProgIDs, so they never went down this path). A `.reg`
   backup of each ProgID key it switches is written to `%ProgramData%\PrroWebCheckTee`.

   **Running it again over an install** — e.g. on a PC where the first two ProgIDs already
   point at the tee and `PrroWebCheckTee.dll` has just been replaced by this one, to add the
   server entries: a ProgID that already points at the tee is left pointing at it, gets no new
   backup, and its recorded real CLSID is **not** rewritten (and a recorded value that is one of
   the tee's own CLSIDs stops the script before anything is changed); the DLL is registered
   again (regasm — so the two new classes exist); the ProgIDs not yet switched are switched.
   Nothing is changed until everything has been looked at; the ProgIDs are switched last.
   `-DryRun` says, per ProgID and registry view, which of the two it would be. *How this was
   checked: by reading the script* (twice) — install.ps1 has never been run without `-DryRun`.

3. **First call** — start 1C and do something harmless that reaches WebCheck (open the
   register form / request the status). Then:

   ```
   powershell -ExecutionPolicy Bypass -File status.ps1
   ```

   It must show `-> the TEE` for each ProgID registered on the PC and a `calls-YYYYMMDD.jsonl`
   with at least one call. Which verbs appear tells which way this 1C goes: plain names
   (`FiscalReceipt`, `StatusBarXML`) = COM object; `AddIn.Call` = equipment driver;
   `Server.…` = the server variant's COM object; `AddIn.Server.…` = the server variant's driver.

4. **Remove** — close 1C, as Administrator:

   ```
   powershell -ExecutionPolicy Bypass -File uninstall.ps1
   ```

   Every ProgID that points at the tee (any of the four) is given back to WebCheck first, before
   anything else. The spool is left in place.

### If something is off

| What you see | What it means | What to do |
|---|---|---|
| 1C cannot create the WebCheck object after install | The tee could not create the real WebCheck through COM (this step is **not verified** — see below) | `uninstall.ps1`; 1C works on WebCheck directly again. Send the error text. |
| 1C works, but no spool file appears | 1C goes through none of the four ProgIDs — most likely an add-in loaded straight from its DLL file, or a ProgID that was not registered when `install.ps1` ran | `uninstall.ps1`. The tee does not cover a DLL loaded by path. Send what `status.ps1` prints. |
| Lines with `Server.…` / `AddIn.Server.…` verbs, but the mirror sends nothing for them | 1C goes through the server variant; the mirror runs with `--server-entrance show`, is a version from before it translated these lines, or could not read them | Nothing is broken on the register. The mirror's journal has a code for each such call (`SERVER_…`, its README); none there: update the mirror. |
| `status.ps1` shows `(WebCheck directly)` after it showed the tee | A WebCheck update re-registered its ProgID | Nothing is broken — recording stopped. Re-run `install.ps1` (after regenerating if the WebCheck version changed); the ProgIDs still pointing at the tee are left as they are. |
| `install.ps1` refuses: registered per-user | One of the four ProgIDs also exists under `HKCU` and would shadow the tee | Not handled; send the output. |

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

The `answer` mode (2026-12-23) uses more of .NET 4.0's own assemblies: `System.Runtime.Serialization`,
`System.Xml`, `System.Xml.Linq`, `System.Core` — loaded when that mode makes its first call, never
by the tee. Not checked on a PC with the Client Profile only.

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

The server variant's entries (2026-12-19):

- Verified: 67 tests (19 new), on Windows (.NET 8 SDK), with and without `-p:TeeNet40=true`:
  every one of the 31 server methods reaches the stand-in with its arguments and its answer
  comes back, under `Server.<method>`; a `ref` result reaches the caller late-bound (as 1C calls)
  and the line has `args` / `out`; a throwing call leaves the `ref` value as passed and rethrows
  the same exception; recording failure changes nothing; the server add-in records
  `AddIn.Server.Call` / `SetProp` while the client add-in still records `AddIn.Call` /
  `SetProp`; the password stays out of server arguments, `out` and `AddIn.Server.*` settings;
  the real-CLSID guard refuses each of the four tee CLSIDs whichever class asks; the scripts'
  tables match the classes. Eight deliberate breakages (no `Server.` prefix, `AddIn.Call` from
  the server add-in, the `ref` result not handed back, no `out`, no named-value redaction for
  `AddIn.Server.*`, the guard checking only the asking class, the generator dropping `ref`, the
  mirror reading `Server.StatusBarXML` as `StatusBarXML`) each turned tests red. Both DLLs build
  (warnings as errors). `smoke.ps1` (45 checks) passed in a 64-bit process with the net461 DLL
  and in a 32-bit one with the net40 DLL, Windows PowerShell 5.1, .NET Framework 4.8; the
  heartbeat file in `%ProgramData%` kept its time (before this change smoke's first call started
  the heartbeat timer, which writes there). The four scripts parse in PowerShell 5.1. The two
  existing generated files are byte for byte what they were.
- **Not verified:** no real 1C has loaded the server classes, and no real
  `WebCheckServer.ClassFiscal` / `vk_WebCheckServer` has been called through them — the
  `ParameterModifier` that a COM proxy needs to hand a `ref` result back is written to the
  documented API, untested against a COM object; the mirror translates these lines, but from
  composed ones only — it has seen no real recording of them; `install.ps1`'s run over an
  existing install and the two new entries in `install.ps1` / `uninstall.ps1` / `status.ps1` were
  checked by reading only — none of the three ran on this change.

The `answer` mode (2026-12-23):

- Verified: 113 tests on Linux (46 new), with and without `-p:TeeNet40=true`, against a stand-in
  service on the loopback: the methods equal the fixture the service's tests read; a call's JSON and
  the answer's way back into 1C's parameters, types and odd characters included; no service, a
  silent one, 15 kinds of nonsense, other HTTP statuses → false and error 4; the register set
  while the service was away; the key's file and password neither sent nor recorded; only an address
  of this PC; the mode's spellings; the heartbeat's counters. Both DLLs build, warnings as errors.
- `smoke.ps1` on Windows, .NET Framework 4.8: the net461 DLL in a 64-bit process and the net40
  one in a 32-bit process, 54 checks each, 9 of them this mode's. `mode.ps1 -DryRun` on a PC with
  the tee installed; `status.ps1`'s mode line there (`tee`).
- Teeth seen (each broken, its tests RED, restored, GREEN): a setting's value recorded; the
  register set while the service was away not sent again; an answer with another number of
  parameters accepted; the last error not cleared; the tee hiding a setting it recorded before;
  another PC's address accepted.
- `install.ps1` (as the tee, `-Mode answer`, `-WithoutWebCheck`), `uninstall.ps1`, `mode.ps1` and
  `status.ps1` on a stand-in registry, Windows PowerShell 5.1, 45 checks: the marks, the order (mode
  before ProgID), every refusal with nothing written, uninstall giving back exactly what stood
  before. Teeth seen: the refusal of the tee without WebCheck, in `install.ps1` and in `mode.ps1`.
- **Not verified:** a real 1C in this mode; the scripts on a real registry without `-DryRun`; a terminal server; the class against the real service (each has been tested
  against a stand-in of the other, with the contract's JSON in both).

**Not verified** — has never been run:

- `install.ps1` without `-DryRun`, and `uninstall.ps1` (they need Administrator and change the
  registry of a PC with a working WebCheck).
- The tee creating the real WebCheck by CLSID inside 1C; 1C calling `ClassFiscalTee` through
  `IDispatch` (late binding, optional parameters); 1C calling `VkWebCheckTee` through the two
  add-in interfaces (COM marshalling of the by-ref parameter array).
- Any real day of work through the tee.
