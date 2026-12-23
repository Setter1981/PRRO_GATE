#!/usr/bin/env bash
# Assemble the parallel-run kit for Windows: the tee DLL, its scripts, the mirror, the
# Maria-304 tap, the WebCheck cashier import, the print service, the setup.
#
#   windows/setup/build.sh [OUT_DIR]          default OUT_DIR: windows/setup/dist
#
# Needs: a .NET SDK (the tee DLL; any OS) and Windows builds of the mirror, of the tap, of the
# import, of the print service and of the gateway. The mirror exe is taken from $MIRROR_EXE when
# set, the tap exe from $TAP_EXE, the import exe from $WEBCHECK_IMPORT_EXE, the print service from
# $PRINT_SERVICE_EXE; otherwise each is built here with
# `cargo build --release` for x86_64-pc-windows-msvc if that target is installed (the import
# compiles SQLite from C: that needs a C compiler for the target). The gateway
# exe (prro.exe) is taken from $GATEWAY_EXE, which must be set: it is built on Windows
# (docs/operations/FIRST_RUN_RUNBOOK.md, 3d).
#
# The scripts and texts are written by kit-scripts.sh (a byte-order mark and CRLF line ends).
set -euo pipefail

here="$(cd "$(dirname "$0")" && pwd)"
root="$(cd "$here/../.." && pwd)"
out="${1:-$here/dist}"
kit="$out/PrroWebCheckRig"
dotnet_bin="${DOTNET:-$(command -v dotnet || echo "$HOME/.dotnet/dotnet")}"

rm -rf "$kit"
mkdir -p "$kit"

echo "== tee DLL"
python3 "$root/windows/webcheck-tee/tools/generate_forwarders.py" --check
DOTNET_CLI_TELEMETRY_OPTOUT=1 DOTNET_NOLOGO=1 "$dotnet_bin" build -c Release -v q "$root/windows/webcheck-tee/src" >/dev/null
cp "$root/windows/webcheck-tee/src/bin/Release/net461/PrroWebCheckTee.dll" "$kit/"

echo "== mirror exe"
if [ -n "${MIRROR_EXE:-}" ]; then
  cp "$MIRROR_EXE" "$kit/prro-webcheck-mirror.exe"
else
  (cd "$root/windows/webcheck-mirror" && cargo build --release --locked --target x86_64-pc-windows-msvc)
  cp "$root/windows/webcheck-mirror/target/x86_64-pc-windows-msvc/release/prro-webcheck-mirror.exe" "$kit/"
fi

echo "== maria304 tap exe"
if [ -n "${TAP_EXE:-}" ]; then
  cp "$TAP_EXE" "$kit/maria304-tap.exe"
else
  (cd "$root/windows/maria304-tap" && cargo build --release --locked --target x86_64-pc-windows-msvc)
  cp "$root/windows/maria304-tap/target/x86_64-pc-windows-msvc/release/maria304-tap.exe" "$kit/"
fi

# The cashiers of a WebCheck register, through the gateway's `admin add-operator` (the gateway
# core reads no other program's data). Only the tool itself: its test stand-in
# (gateway-stand-in.exe) is never put into the kit.
echo "== webcheck import exe"
if [ -n "${WEBCHECK_IMPORT_EXE:-}" ]; then
  cp "$WEBCHECK_IMPORT_EXE" "$kit/prro-webcheck-import.exe"
else
  (cd "$root/windows/webcheck-import" && cargo build --release --locked --target x86_64-pc-windows-msvc --bin prro-webcheck-import)
  cp "$root/windows/webcheck-import/target/x86_64-pc-windows-msvc/release/prro-webcheck-import.exe" "$kit/"
fi

# The print service: a program of its own, a member of the gateway's workspace. A person turns it
# on (print-service-on.cmd, print-session-on.cmd); the kit does not.
echo "== print service exe"
if [ -n "${PRINT_SERVICE_EXE:-}" ]; then
  cp "$PRINT_SERVICE_EXE" "$kit/print-service.exe"
else
  (cd "$root/rust" && cargo build --release --locked --target x86_64-pc-windows-msvc -p print-service --bin print-service)
  cp "$root/rust/target/x86_64-pc-windows-msvc/release/print-service.exe" "$kit/"
fi

echo "== gateway exe"
[ -n "${GATEWAY_EXE:-}" ] || { echo "GATEWAY_EXE is not set: the Windows build of the gateway (prro.exe)" >&2; exit 1; }
cp "$GATEWAY_EXE" "$kit/prro.exe"
# The line tables of a Windows build are in prro.pdb beside the exe (rust/Cargo.toml,
# [profile.release] debug): without it a crash record's backtrace has symbols but no lines.
gateway_pdb="${GATEWAY_EXE%.exe}.pdb"
if [ -f "$gateway_pdb" ]; then
  cp "$gateway_pdb" "$kit/prro.pdb"
else
  echo "warning: $gateway_pdb not found - crash backtraces from this kit will have no line numbers" >&2
fi

echo "== scripts"
bash "$here/kit-scripts.sh" "$kit"
# The developer's answers for the rehearsal gateway (README.md, "Answers file"): optional, never
# committed.
if [ -n "${GATEWAY_ANSWERS:-}" ]; then
  cp "$GATEWAY_ANSWERS" "$kit/gateway-answers.json"
fi

(cd "$kit" && sha256sum * > "$out/PrroWebCheckRig.sha256")
(cd "$out" && rm -f PrroWebCheckRig.zip && python3 - <<'PY'
import zipfile, pathlib
root = pathlib.Path("PrroWebCheckRig")
with zipfile.ZipFile("PrroWebCheckRig.zip", "w", zipfile.ZIP_DEFLATED) as z:
    for p in sorted(root.iterdir()):
        z.write(p, p.as_posix())
PY
)
echo "kit:  $kit"
echo "zip:  $out/PrroWebCheckRig.zip"
ls -1 "$kit"
