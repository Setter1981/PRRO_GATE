# Windows builds on Linux — and the Vista stand-ins

The gateway (`rust/prro`) and the site tools (`windows/*`) are cross-compiled on Linux for two
Windows platforms:

| folder    | target                  | for                                    |
|-----------|-------------------------|----------------------------------------|
| `vista32` | `i686-win7-windows-gnu` | 32-bit old Windows: Vista, 7 (and a 64-bit old Windows) |
| `win64`   | `x86_64-pc-windows-gnu` | 64-bit Windows                         |

Everything a released program is built from is in this checkout: these scripts, the stand-ins
(`vista-shim/shim.c`), the sources. What is still taken from the machine is listed under
[What the machine must have](#what-the-machine-must-have).

## Files

| file | what |
|------|------|
| `build-one.sh` | one program for one platform → a stripped `.exe` (vista32: with the stand-ins and the import check) |
| `build-kit.sh` | the whole set, both platforms, from the checkout's commit, with `VERSION.txt`; the list of programs is `PROGRAMS` at its top |
| `check-vista-imports.sh` | the import check of a vista32 `.exe` (below); run by `build-one.sh`, usable on any program |
| `common.sh` | sourced by both: the checkout, the toolchain, cargo |
| `vista-shim/shim.c` | the stand-ins (below) |
| `vista-shim/stress/` | the lock stress program for the `TryAcquireSRWLockExclusive` stand-in |
| `vista-shim/diag/netdiag.c` | diagnostic: does, one call at a time, what the network library (mio) does to wait on a socket |
| `vista-shim/diag/tlsdiag.c` | diagnostic: name, plain connection and Windows' trusted roots for the tax service's TEST server |

`shim.c`, `stress/` and the two diagnostics are the files that were built and run on the Vista
PC, copied byte for byte. Their comments still say "EXPERIMENT" / "DIAGNOSTIC": that is what
they were written as, and the text was left as it was proven.

## Building

```sh
# the whole set from this checkout's commit (refuses local changes):
bash windows/cross-build/build-kit.sh [<output root>]       # default $HOME/kit-out
#   -> <output root>/<commit>/vista32/*.exe, win64/*.exe, VERSION.txt

# one program:
bash windows/cross-build/build-one.sh vista32 rust prro prro [<out.exe>]
bash windows/cross-build/build-one.sh vista32 windows/webcheck-mirror prro-webcheck-mirror prro-webcheck-mirror
bash windows/cross-build/build-one.sh win64   rust prro prro

# the unoptimised gateway (what the first Vista trial ran):
PRRO_PROFILE=debug bash windows/cross-build/build-one.sh vista32 rust prro prro

# the lock stress program (its own small package):
bash windows/cross-build/build-one.sh vista32 windows/cross-build/vista-shim/stress lock-stress lock-stress
```

Environment (all optional): `PRRO_TARGET_DIR` (build-one) / `PRRO_TARGET_ROOT` (build-kit) —
cargo's target folders, default `$HOME/targets/cross-build/<checkout>/<platform>`, one per
checkout (two checkouts building into one target folder take each other's artifacts: cargo
names a path package's artifacts by its place in the workspace and judges them fresh by file
times — never point two checkouts at one folder); `PRRO_PROFILE`
`release` (default) or `debug`; `PRRO_TOOLCHAIN` — default the channel of
`rust/rust-toolchain.toml`; `PRRO_CARGO` — default `cargo` on `PATH`, else
`$HOME/.cargo/bin/cargo`. `RUSTFLAGS` must not be set: the scripts set the target's flags
themselves.

The kit is assembled in `<commit>.partial` and renamed to `<commit>` only when every program
is built and checked; an existing `<commit>` is never overwritten. A failure: the rest is still
built, `FAILED.txt` lists what failed, no `VERSION.txt`, exit 1. A checkout that changed while
the kit was built is a failure too.

The installers (`../installer`) are the kit's last step, taken when `PRRO_TEE_DLL` names a built
`PrroWebCheckTee.dll` (nothing here compiles it: it needs a .NET SDK, `../setup/build.sh`) and NSIS 3
is there (`NSIS_HOME`, default `$HOME/opt/nsis`, else `makensis` on `PATH`):
`<commit>/prro-setup-<version>-<platform>-test.exe` (never the production one) and beside each a `.txt` of its contents. Without the
variable the kit is built as before and `VERSION.txt` says there is no installer.

To add a program to the kit: one line in `PROGRAMS` —
`"<package folder> <cargo package> <binary>"`, e.g. `"rust prro-updater prro-updater"` for a
member of the gateway's workspace.

The diagnostics are not part of any build; each one's first comment has its compiler line
(`i686-w64-mingw32-gcc -O1 -Wall netdiag.c -o netdiag.exe -lws2_32 -lntdll`,
`i686-w64-mingw32-gcc -O1 -Wall -static tlsdiag.c -o tlsdiag.exe -lws2_32 -lcrypt32`).

### What the machine must have

- rustup with the toolchain of `rust/rust-toolchain.toml` (today `1.95.0`), its `rust-src`
  component (vista32: `-Zbuild-std`) and the `x86_64-pc-windows-gnu` target (win64);
- mingw-w64: `i686-w64-mingw32-gcc-posix` / `g++-posix` / `ar` / `strip` / `objdump`
  (Ubuntu `gcc-mingw-w64-i686-posix`, `g++-mingw-w64-i686-posix`, `binutils-mingw-w64-i686`)
  and `x86_64-w64-mingw32-gcc` / `g++` / `ar` / `strip` / `objdump`
  (`gcc-mingw-w64-x86-64-win32`, `g++-mingw-w64-x86-64-win32`, `binutils-mingw-w64-x86-64`) —
  the builds so far used GCC 13 (13-posix for i686, 13-win32 for x86_64);
- git, and the crates in cargo's registry or the network to fetch them (`--locked`).

The build server that made the kits so far has exactly this; its global cargo config only
sets a linker for Linux-host code (build scripts), which the Windows programs do not contain.

## vista32: the target and its flags

`i686-win7-windows-gnu` is a tier-3 target: no standard library is shipped for it, so it is
built from source with the stable compiler (`-Zbuild-std=std,panic_abort`, allowed by
`RUSTC_BOOTSTRAP=1`). The mingw-w64 toolchain links `msvcrt.dll`: no Visual C++ runtime to
install. `--cfg has_std`: indexmap 1.9's build script looks for `std` in the sysroot, finds
none when std is built from source, and drops its default hasher — tower 0.4 then does not
compile.

The 32-bit `win7` build imports a few names that Vista does not have or treats differently.
They are what `shim.c` replaces.

## The stand-ins (`vista-shim/shim.c`)

A small C file compiled with `i686-w64-mingw32-gcc-posix -O2 -Wall -Wextra -c` and linked in
FRONT of everything (`-Zpre-link-arg=<shim.o>`, not `-C link-arg`): its definitions take the
names before the linker reaches the import libraries, so the program no longer asks Windows for
them at start. On Windows 7 and later each stand-in finds the real function at its first call
and only passes the call on. Only where it is missing, or refuses (Vista), does the fallback
run. No `<windows.h>`: its declarations would mark these names as imports.

| name | Vista | the stand-in |
|------|-------|--------------|
| `TryAcquireSRWLockExclusive` (Windows 7+) | not there: the program does not start | the real one if there; else one atomic "set bit 0 of the lock, tell whether it was clear" — what Windows 7's own function and Vista's `AcquireSRWLockExclusive` fast path do. **Not documented by Microsoft for Vista.** |
| `K32GetProcessMemoryInfo` (Windows 7+) | not there: the program does not start | the real one, else `GetProcessMemoryInfo` from `psapi.dll`; else "could not read" |
| `WSASocketW` with `WSA_FLAG_NO_HANDLE_INHERIT` (Windows 7 SP1+) | refuses the flag (`WSAEINVAL`, 10022) | asks again without the flag and clears the handle's inherit bit (`SetHandleInformation`) — what Rust's std does for its own sockets; socket2 (tokio, hyper) does not |
| `NtCreateFile` as mio calls it, through `__imp_NtCreateFile` | `SetFileCompletionNotificationModes` on `\Device\Afd\Mio` opened with `SYNCHRONIZE` alone → `ERROR_ACCESS_DENIED` | on Windows 6.0 only, for that device and that request: adds `FILE_READ_ATTRIBUTES \| FILE_WRITE_ATTRIBUTES`; everything else passes through |
| `FindFirstFileExW` with `FindExInfoBasic` / `FIND_FIRST_EX_LARGE_FETCH` (Windows 7+) | `ERROR_INVALID_PARAMETER` (87): `std::fs::read_dir` cannot list a folder | on that answer, again with `FindExInfoStandard` and without the flag |

A caller with a generated import table (raw-dylib crates) reaches a function through
`__imp_<name>` instead of by name: the shim defines `__imp_WSASocketW`, `__imp_NtCreateFile`
and `__imp_FindFirstFileExW` pointing at the stand-ins.

`PRRO_VISTA_SHIM_FORCE` (set to anything) makes every stand-in take its fallback on any
Windows — only to try the fallback code on a PC that is not a Vista. The stress program prints
whether the lock fallback was used (`prro_vista_shim_fallback_used`); the shim has such a flag
for each fallback.

### The import check

After each vista32 build the stripped program's import table (`i686-w64-mingw32-objdump -p`)
is searched for `TryAcquireSRWLockExclusive|K32GetProcessMemoryInfo|WSASocketW|FindFirstFileExW`
(`check-vista-imports.sh`). The count must be 0 — those names must come from the stand-ins, not
from Windows. A non-zero count, or an import table that cannot be read, fails `build-one.sh`
(and with it the kit), and the program is not left at its output path. The same script checks
any `.exe` by hand: `bash windows/cross-build/check-vista-imports.sh <program.exe>...`.

### What was proven on a real Vista, and what was not

From the comments in the files and the trial notes of 2026-12-17 / 18, on the site's PC
(Windows Vista SP2, 32-bit):

- **Measured there:** Vista refuses `WSA_FLAG_NO_HANDLE_INHERIT` (10022); the AFD helper device
  opened as mio does (`SYNCHRONIZE` alone) cannot take `SetFileCompletionNotificationModes`,
  and can with the two attribute rights added — `netdiag.c`, variants A and C; listing a folder
  with `FindExInfoBasic` fails with 87 (the mirror could not list the recorder's folder).
  Each of these is why the corresponding stand-in exists.
- **Run there, 2026-12-17, with the unoptimised gateway and the stress program** (the shim
  then had every stand-in but `FindFirstFileExW`): the lock stress program, 30 s on the
  fallback path, `RESULT: OK`; the gateway's `--version` / `--help`, `migrate`, `doctor`
  (local checks), `admin add-fn`, and `serve` answering `GET /v1/status`. The TLS connection
  to the tax service's TEST server needed the two Let's Encrypt roots (ISRG Root X1, X2) added
  to Windows' root store — Vista's has neither (`tlsdiag.c`); with them added the connection
  was made. Whether the `FindFirstFileExW` fallback (added 2026-12-18) was then seen working on
  that PC is not recorded in these files.
- **Seen there since 2026-12-18, with the unoptimised gateway and the mirror (all five
  stand-ins):** the gateway in a parallel run against the tax service's TEST server — several
  hundred documents signed and accepted over the first day and night, no crash, no stopped
  register; the mirror listing the recorder's folder (the `FindFirstFileExW` fallback) and
  repeating every recorded operation. That is an observation of one PC over one day, not a
  proof.
- **Not proven on Vista:** the `TryAcquireSRWLockExclusive` fallback relies on the
  undocumented layout of an SRW lock (it passed the stress program and the run above, nothing
  more); the optimised build (`PRRO_PROFILE=release`, the default here) was not tried on Vista
  when these files were moved; `BCryptGenRandom` with the system generator flag (documented as
  unsupported on Vista) was not looked at — the run above signed without a failure.
- **Windows 7 and later:** each stand-in passes the call to the real function. On Windows 11,
  with the shim's first version (the lock and memory stand-ins only), the stress program and
  the gateway's Windows smoke test passed both normally and with `PRRO_VISTA_SHIM_FORCE`. On
  2026-12-19 the optimised gateway with all five stand-ins passed the same smoke test on a
  64-bit Windows, normally and with `PRRO_VISTA_SHIM_FORCE`. No Windows 7 PC has run these
  builds.

Windows XP is impossible: it has no `bcrypt.dll` / `ncrypt.dll`.
