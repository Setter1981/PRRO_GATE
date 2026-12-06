# Parallel-run kit — setup

One folder the operator double-clicks on the register PC: the WebCheck tee
(`windows/webcheck-tee`) and the mirror (`windows/webcheck-mirror`), with an installer that
asks for Administrator rights itself, refuses while 1C is running, checks the DLL before
touching anything, and can be undone.

```
windows/setup/build.sh            # → dist/PrroWebCheckRig/ and dist/PrroWebCheckRig.zip
MIRROR_EXE=/path/to/prro-webcheck-mirror.exe windows/setup/build.sh   # use a prebuilt mirror
```

| In the kit | |
|---|---|
| `setup.cmd` → `setup.ps1` | 1C closed? → `smoke.ps1` → copy to `%ProgramFiles%\PrroWebCheckRig` → `install.ps1` → `status.ps1`. `setup.ps1 -DryRun` looks only. |
| `uninstall.cmd`, `status.cmd` | the tee's own scripts, with elevation where needed |
| `summary.cmd PROD=TEST` | `prro-webcheck-mirror translate --summary` over every recorded day — counts only |
| `README.txt` | the operator's instructions (Russian) |

The kit's `.ps1` files and `README.txt` are written with a UTF-8 byte-order mark and CRLF by
`build.sh`: Windows PowerShell 5.1 reads a script without the mark as ANSI and would garble the
Russian messages. The sources here have neither.

No gateway in the kit: it records and translates, it does not fiscalize.

Verified on Windows 11 (2026-12-06): `setup.ps1 -DryRun` in a 64-bit and a 32-bit PowerShell
(install folder resolves to the real `Program Files` in both), the refusal of a real run
without Administrator rights. **Not verified:** a real run — `setup.cmd` with the UAC prompt,
the copy, `install.ps1`, and `uninstall.cmd`.
