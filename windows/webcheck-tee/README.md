# WebCheck tee

A COM class that 1C creates **instead of** `WebCheck.ClassFiscal`. Every call is passed to the
real WebCheck unchanged, its answer is returned unchanged, and one line describing the call is
appended to a spool file. The register keeps working on WebCheck exactly as before; the spool
is what the gateway-side mirror reads to replay the same day on the test fiscal number.

```
1C ──► PrroWebCheckTee.ClassFiscalTee ──► WebCheck.ClassFiscal ──► DPS      (production, untouched)
                    │
                    └─► %ProgramData%\PrroWebCheckTee\spool\calls-YYYYMMDD.jsonl
                                        │
                                        └─► mirror ─► local gateway (test FN)   (not in this folder)
```

The tee does not talk to the gateway, to DPS or to the network. It only writes that file.

## What it guarantees

| | |
|---|---|
| Pass-through | All 55 public methods of `ClassFiscal` (WebCheck 6.0.8) and its two public fields. Same names, same parameters, same defaults. |
| WebCheck's answer wins | Return values and exceptions reach 1C as WebCheck produced them. |
| Recording cannot break a call | Disk full, locked file, missing folder: the call is already answered and stays so. The only cost is time: one file append with a flush per call; if another 1C process holds the spool, at most 2 s, after which the line is dropped. |
| No calls of its own | `StatusBarXML()` **consumes** the pending Z/X report inside WebCheck, so the tee never "peeks". It records only the calls 1C makes. |
| No key password on disk | Any XML attribute or element whose **name** contains `pass` (any case: `keypass`, `KeyPass`, `KEYPASS`, `Pass`, `ePass`, `password`…) is written as `***` — in every argument of every method and in return values. `WriteSettingsINI(fn, name, value)` drops the value when the name contains `pass`. WebCheck itself still receives the real password. |
| No fallback | If the real WebCheck cannot be created, creating the tee fails — 1C sees "object could not be created", as if WebCheck were missing. The tee never answers in WebCheck's place. |

## What is in the spool

One JSON object per line, UTF-8, one file per day:

```json
{"v":1,"ts":"2026-12-07T10:30:15.1230000+02:00","pid":4242,"n":7,"verb":"FiscalReceipt",
 "args":["<check fn=\"4000000001\" …>"],"ret":"true","error":null,"elapsed_ms":412}
```

`n` increases by one per call within one 1C process; `ret` is `"true"` / `"false"` / the returned
string, or `null` when the method threw (then `error` is `Type: message`).

**The spool holds real receipts** (goods, sums, the fiscal number, cashier names). It stays on
the register PC. Do not copy it into this repository, a ticket or a chat.

## Build

Needs only a .NET SDK (8 or newer) — Windows, Linux or WSL; no Visual Studio:

```
dotnet build -c Release windows/webcheck-tee/src
```

Output: `windows/webcheck-tee/src/bin/Release/net461/PrroWebCheckTee.dll` (.NET Framework 4.6.1,
AnyCPU — the framework WebCheck itself targets).

Tests (any OS):

```
dotnet test windows/webcheck-tee/tests
python3 windows/webcheck-tee/tools/generate_forwarders.py --check
```

The forwarding methods and the tests' stand-in WebCheck are generated from the decompiled
`docs/webcheck_reverse_v2/WebCheck/ClassFiscal.cs`. After a WebCheck update: refresh the
decompiled source, run the generator without `--check`, rebuild.

## On the register PC

Copy into one folder: `PrroWebCheckTee.dll`, `smoke.ps1`, `install.ps1`, `status.ps1`,
`uninstall.ps1`. Keep the folder — the registration points at the DLL where it lies.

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

   It records WebCheck's CLSID, registers the tee, and — last — points the ProgID
   `WebCheck.ClassFiscal` at the tee. A `.reg` backup of the ProgID key is written to
   `%ProgramData%\PrroWebCheckTee`.

3. **First call** — start 1C and do something harmless that reaches WebCheck (open the
   register form / request the status). Then:

   ```
   powershell -ExecutionPolicy Bypass -File status.ps1
   ```

   It must show `-> the TEE` and a `calls-YYYYMMDD.jsonl` with at least one call.

4. **Remove** — close 1C, as Administrator:

   ```
   powershell -ExecutionPolicy Bypass -File uninstall.ps1
   ```

   The ProgID is given back to WebCheck first, before anything else. The spool is left in place.

### If something is off

| What you see | What it means | What to do |
|---|---|---|
| 1C cannot create the WebCheck object after install | The tee could not create the real WebCheck through COM (this step is **not verified** — see below) | `uninstall.ps1`; 1C works on WebCheck directly again. Send the error text. |
| 1C works, but no spool file appears | 1C does not go through `WebCheck.ClassFiscal`: it uses the equipment-driver add-in `AddIn.vk_WebCheck` or the server variant `WebCheckServer.ClassFiscal`, which create WebCheck internally | `uninstall.ps1`. The tee does not cover those two entry points yet. |
| `status.ps1` shows `(WebCheck directly)` after it showed the tee | A WebCheck update re-registered its ProgID | Nothing is broken — recording stopped. Re-run `install.ps1` (after regenerating if the WebCheck version changed). |
| `install.ps1` refuses: registered per-user | `WebCheck.ClassFiscal` also exists under `HKCU` and would shadow the tee | Not handled; send the output. |

## Verified / not verified

Verified (2026-12-06):

- 31 unit tests on Linux against the **same source files** as the DLL: every method reaches the
  real object with its arguments and returns its answer; the method list equals the real
  class's; exceptions pass through as the same object; an unwritable spool changes nothing for
  the caller; two writers do not tear lines; the password reaches WebCheck but not the spool.
  Six deliberate breakages of the tee each turned these tests red.
- `smoke.ps1` on Windows 11, .NET Framework 4.8, in a 64-bit and a 32-bit process: the built
  DLL loads, forwards, records, redacts.
- `install.ps1 -DryRun` and `status.ps1` on a PC with WebCheck installed: the ProgID and the real
  CLSID are found in both registry views; nothing was changed.

**Not verified** — has never been run:

- `install.ps1` without `-DryRun`, and `uninstall.ps1` (they need Administrator and change the
  registry of a PC with a working WebCheck).
- The tee creating the real WebCheck by CLSID inside 1C, and 1C calling the tee through
  `IDispatch` (late binding, optional parameters).
- Any real day of work through the tee.
