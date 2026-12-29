#!/usr/bin/env bash
# The script and text files of the kit, the way Windows needs them: the kit (build.sh) and the
# installer (../installer/build.sh) take them from here.
#
#   windows/setup/kit-scripts.sh KIT_DIR      write them into KIT_DIR (which must exist)
#   . windows/setup/kit-scripts.sh            only define with_bom_crlf and crlf
#
# The PowerShell scripts, README and settings are written with a UTF-8 byte-order mark and CRLF
# line ends: Windows PowerShell 5.1 reads a script without the mark as ANSI, which would turn the
# Russian and Ukrainian messages into garbage. .cmd files: CRLF, no mark (cmd.exe would try to run
# the mark as a command).

with_bom_crlf() { printf '\xEF\xBB\xBF' > "$2"; sed 's/\r$//; s/$/\r/' "$1" >> "$2"; }
crlf() { sed 's/\r$//; s/$/\r/' "$1" > "$2"; }

write_kit_scripts() {
  local kit="$1" here root f
  here="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
  root="$(cd "$here/../.." && pwd)"
  for f in install.ps1 uninstall.ps1 mode.ps1 status.ps1 smoke.ps1; do
    with_bom_crlf "$root/windows/webcheck-tee/$f" "$kit/$f"
  done
  for f in setup.ps1 rehearsal.ps1 rig-mapping.ps1 rig-webcheck.ps1 rig-trust.ps1 rig-mode.ps1 rig-answer.ps1 rig-print.ps1 \
           webcheck-answer-trial.ps1 mapping.ps1 maria-tap.ps1 README.txt \
           print-service.toml print-service-trial.ps1 print-session-trial.ps1; do
    with_bom_crlf "$here/$f" "$kit/$f"
  done
  # For whoever puts the gateway in WebCheck's place: the kit's own messages name this file.
  with_bom_crlf "$root/docs/operations/webcheck-replacement.md" "$kit/webcheck-replacement.txt"
  # The fonts built into print-service.exe: their licence goes wherever the program goes.
  with_bom_crlf "$root/rust/print-service/fonts/LICENSE-DejaVu.txt" "$kit/print-service-fonts-license.txt"
  for f in setup.cmd uninstall.cmd status.cmd summary.cmd gateway-setup.cmd gateway-start.cmd \
           mirror-start.cmd autostart-on.cmd autostart-off.cmd journal.cmd reconcile.cmd rehearsal-status.cmd \
           mapping.cmd gateway-install.cmd gateway-add-register.cmd gateway-service-on.cmd gateway-service-off.cmd \
           print-service-on.cmd print-service-off.cmd print-service-trial.cmd \
           setup-files-only.cmd webcheck-answer-service-on.cmd webcheck-answer-service-off.cmd \
           webcheck-answer-on.cmd webcheck-answer-off.cmd webcheck-answer-status.cmd webcheck-answer-trial.cmd \
           print-session-on.cmd print-session-off.cmd print-session-trial.cmd \
           maria-tap-on.cmd maria-tap-off.cmd maria-tap-status.cmd; do
    crlf "$here/$f" "$kit/$f"
  done
}

if [ "${BASH_SOURCE[0]}" = "$0" ]; then
  set -euo pipefail
  [ $# -eq 1 ] && [ -d "$1" ] || { echo "usage: kit-scripts.sh KIT_DIR (an existing folder)" >&2; exit 1; }
  write_kit_scripts "$1"
fi
