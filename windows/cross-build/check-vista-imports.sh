#!/usr/bin/env bash
# The import check of a 32-bit old-Windows program (README.md, "The import check"):
#
#   windows/cross-build/check-vista-imports.sh <program.exe>...
#
# The names Vista lacks (TryAcquireSRWLockExclusive, K32GetProcessMemoryInfo) or treats
# differently (WSASocketW, FindFirstFileExW) must come from the stand-ins of vista-shim/shim.c,
# never from Windows' import table. Prints the count for each program; exit 0 = every count is
# 0; exit 1 = a program imports one of them (listed), or its import table could not be read.
# build-one.sh runs it after every vista32 build; it can be run on any .exe (before signing).
set -euo pipefail

objdump="${PRRO_OBJDUMP:-i686-w64-mingw32-objdump}"
vista_names='TryAcquireSRWLockExclusive|K32GetProcessMemoryInfo|WSASocketW|FindFirstFileExW'

[ $# -ge 1 ] || {
    echo "usage: check-vista-imports.sh <program.exe>..." >&2
    exit 2
}
command -v "$objdump" >/dev/null 2>&1 || {
    echo "check-vista-imports.sh: $objdump not found (mingw-w64)" >&2
    exit 2
}

# grep reads the text from a here-string, not from a pipe: `grep -q` stops at the first match,
# and with pipefail the writer's SIGPIPE would make a found line look like a missing one.
rc=0
for exe in "$@"; do
    if ! imports="$("$objdump" -p "$exe" 2>&1)"; then
        echo "FAIL  $exe: $objdump could not read it" >&2
        rc=1
        continue
    fi
    if ! grep -q 'DLL Name:' <<<"$imports"; then
        echo "FAIL  $exe: no import table read" >&2
        rc=1
        continue
    fi
    count="$(grep -c -E "$vista_names" <<<"$imports" || true)"
    if [ "$count" = 0 ]; then
        echo "ok    $exe: imports that Vista lacks or treats differently: 0"
    else
        echo "FAIL  $exe: imports that Vista lacks or treats differently: $count" >&2
        grep -E "$vista_names" <<<"$imports" | sed 's/^/        /' >&2 || true
        rc=1
    fi
done
exit "$rc"
