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
# The PowerShell scripts and README of the kit are written with a UTF-8 byte-order mark and
# CRLF line ends: Windows PowerShell 5.1 reads a script without the mark as ANSI, which would
# turn the Russian messages into garbage.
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

# Text files: BOM + CRLF for PowerShell 5.1 and Notepad; .cmd files: CRLF, no BOM (cmd.exe
# would try to run the mark as a command).
with_bom_crlf() { printf '\xEF\xBB\xBF' > "$2"; sed 's/\r$//; s/$/\r/' "$1" >> "$2"; }
crlf() { sed 's/\r$//; s/$/\r/' "$1" > "$2"; }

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
for f in install.ps1 uninstall.ps1 mode.ps1 status.ps1 smoke.ps1; do
  with_bom_crlf "$root/windows/webcheck-tee/$f" "$kit/$f"
done
with_bom_crlf "$here/setup.ps1" "$kit/setup.ps1"
with_bom_crlf "$here/rehearsal.ps1" "$kit/rehearsal.ps1"
with_bom_crlf "$here/rig-mapping.ps1" "$kit/rig-mapping.ps1"
with_bom_crlf "$here/rig-webcheck.ps1" "$kit/rig-webcheck.ps1"
with_bom_crlf "$here/rig-trust.ps1" "$kit/rig-trust.ps1"
with_bom_crlf "$here/rig-answer.ps1" "$kit/rig-answer.ps1"
with_bom_crlf "$here/webcheck-answer-trial.ps1" "$kit/webcheck-answer-trial.ps1"
with_bom_crlf "$here/mapping.ps1" "$kit/mapping.ps1"
with_bom_crlf "$here/maria-tap.ps1" "$kit/maria-tap.ps1"
with_bom_crlf "$here/README.txt" "$kit/README.txt"
# For whoever puts the gateway in WebCheck's place: the kit's own messages name this file.
with_bom_crlf "$root/docs/operations/webcheck-replacement.md" "$kit/webcheck-replacement.txt"
with_bom_crlf "$here/print-service.toml" "$kit/print-service.toml"
with_bom_crlf "$here/print-service-trial.ps1" "$kit/print-service-trial.ps1"
with_bom_crlf "$here/print-session-trial.ps1" "$kit/print-session-trial.ps1"
for f in setup.cmd uninstall.cmd status.cmd summary.cmd gateway-setup.cmd gateway-start.cmd \
         mirror-start.cmd autostart-on.cmd autostart-off.cmd journal.cmd reconcile.cmd rehearsal-status.cmd \
         mapping.cmd gateway-add-register.cmd gateway-service-on.cmd gateway-service-off.cmd \
         print-service-on.cmd print-service-off.cmd print-service-trial.cmd \
         setup-files-only.cmd webcheck-answer-service-on.cmd webcheck-answer-service-off.cmd \
         webcheck-answer-on.cmd webcheck-answer-off.cmd webcheck-answer-status.cmd webcheck-answer-trial.cmd \
         print-session-on.cmd print-session-off.cmd print-session-trial.cmd \
         maria-tap-on.cmd maria-tap-off.cmd maria-tap-status.cmd; do
  crlf "$here/$f" "$kit/$f"
done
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
