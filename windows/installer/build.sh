#!/usr/bin/env bash
# The installer of the product: one prro-setup-<version>-<platform>-<mode>.exe from a BUILT kit folder.
#
#   windows/installer/build.sh --kit DIR --out DIR [--dll FILE] [--without answers] [--without print]
#                              [--stage DIR] [--mode test|production --i-have-the-operators-word]
#
#   --mode MODE    test (the default): the gateway it installs talks to the tax service's TEST server.
#                  production: to the real one, and its receipts are fiscal. Built only on the
#                  operator's word for this very release, said by the second flag; no script of this
#                  repository passes it. Never run a production installer on CI or a build server
#                  (docs/operations/windows-installer.md).
#   --kit DIR      the folder of ../setup/build.sh (programs, the DLL and the scripts), or one platform's
#                  folder of ../cross-build/build-kit.sh (programs only: the scripts are then taken
#                  from THIS checkout, by ../setup/kit-scripts.sh)
#   --out DIR      where the installer goes; beside it <installer>.txt - what is in it and what was
#                  left out. An installer already there is never overwritten.
#   --dll FILE     PrroWebCheckTee.dll, when DIR has none. Nothing is compiled here.
#   --without X    build it without a component whose programs the folder does not have: answers
#                  (prro-webcheck-mirror.exe, PrroWebCheckTee.dll), print (print-service.exe).
#                  A missing program without this is an error: an installer never lacks a component silently.
#   --stage DIR    keep what makensis was given in DIR (a new folder), to look at it
#
# The version and the platform are read from prro.exe itself (its own version line), so the name
# cannot disagree with the program inside. What is left out: excluded.txt. Not signed.
#
# Needs python3 and NSIS 3: $NSIS_HOME (default $HOME/opt/nsis: usr/bin/makensis, usr/share/nsis),
# else makensis on PATH, else the usual Windows folder.
set -euo pipefail

die() { echo "installer/build.sh: $*" >&2; exit 1; }

here="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
setup="$(cd "$here/../setup" && pwd)"
# shellcheck source=../setup/kit-scripts.sh
. "$setup/kit-scripts.sh"

source_kit='' out='' dll='' keep='' answers=1 print=1 mode=test word=0
while [ $# -gt 0 ]; do
  if [ "$1" = --i-have-the-operators-word ]; then word=1; shift; continue; fi
  [ $# -ge 2 ] || die "$1 needs a value (or is not known)"
  case "$1" in
    --kit) source_kit="$2" ;;
    --out) out="$2" ;;
    --dll) dll="$2" ;;
    --stage) keep="$2" ;;
    --mode) mode="$2" ;;
    --without)
      case "$2" in
        answers) answers=0 ;;
        print) print=0 ;;
        *) die "--without answers | print, not '$2'" ;;
      esac ;;
    *) die "unknown option $1" ;;
  esac
  shift 2
done
case "$mode" in
  test) [ "$word" = 0 ] || die "--i-have-the-operators-word goes only with --mode production" ;;
  production)
    [ "$word" = 1 ] || die "--mode production: REFUSED without --i-have-the-operators-word. A production installer makes REAL fiscal receipts and is built only on the operator's word for this release."
    echo "!!!!!!!! PRODUCTION INSTALLER: the gateway it installs issues REAL FISCAL RECEIPTS. Do not run it here. !!!!!!!!" ;;
  *) die "--mode test | production, not '$mode'" ;;
esac
[ -d "$source_kit" ] || die "--kit: no such folder: '$source_kit'"
[ -n "$out" ] || die "--out is required"
[ -f "$source_kit/prro.exe" ] || die "no prro.exe in $source_kit"
[ -z "$keep" ] || [ ! -e "$keep" ] || die "--stage: $keep is already there"
mkdir -p "$out"
out="$(cd "$out" && pwd)"
python="$(command -v python3 || command -v python || true)"
[ -n "$python" ] || die "python3 not found"

# ---- makensis
nsis_home="${NSIS_HOME:-$HOME/opt/nsis}"
if [ -x "$nsis_home/usr/bin/makensis" ]; then
  makensis="$nsis_home/usr/bin/makensis"
  export NSISDIR="$nsis_home/usr/share/nsis"
elif [ -n "${NSIS_HOME:-}" ]; then
  die "NSIS_HOME=$NSIS_HOME has no usr/bin/makensis"
elif command -v makensis >/dev/null 2>&1; then
  makensis="$(command -v makensis)"
elif [ -x "/c/Program Files (x86)/NSIS/makensis.exe" ]; then
  makensis="/c/Program Files (x86)/NSIS/makensis.exe"
else
  die "NSIS not found: neither $nsis_home/usr/bin/makensis nor makensis on PATH. Install NSIS 3 (Debian/Ubuntu: apt install nsis; Windows: choco install nsis) or name its folder in NSIS_HOME."
fi

# ---- the version and the platform, from the program
line="$("$python" - "$source_kit/prro.exe" <<'PY'
import re, sys
data = open(sys.argv[1], "rb").read()
# VERSION_LINE of rust/prro/src/telemetry/mod.rs; the help text's example is the same shape in
# backquotes: `prro 0.2.4+16706dfe (...)`.
found = {
    m.group(2).decode()
    for m in re.finditer(rb"(`prro )?(\d+\.\d+\.\d+\+[0-9a-z.]+ \([a-z0-9_]+-[a-z0-9_-]+\))", data)
    if m.group(1) is None
}
if len(found) != 1:
    sys.exit(f"prro.exe names {len(found)} version lines, expected one: {sorted(found)}")
print(found.pop())
PY
)" || die "cannot read the version of $source_kit/prro.exe"
line="${line%$'\r'}"
build="${line%% *}"
version="${build%%+*}"
target="${line##*(}"
target="${target%)}"
case "$target" in
  x86_64-*-windows-*) platform=win64 ;;
  i686-*-windows-*) platform=vista32 ;;
  *) die "prro.exe is built for '$target', no installer for that" ;;
esac
name="prro-setup-$version-$platform-$mode.exe"
[ ! -e "$out/$name" ] || die "$out/$name is already there: move it away first"
echo "== $name: prro $build ($target), mode $mode"

# ---- the stage: setup.nsi, installer.ps1, kit/ and two generated files, side by side
work="$(mktemp -d)"
trap 'rm -rf "$work"' EXIT
kit="$work/kit"
mkdir "$kit"
find "$source_kit" -maxdepth 1 -type f -exec cp {} "$kit/" \;
[ -z "$dll" ] || cp "$dll" "$kit/PrroWebCheckTee.dll"
if [ -f "$kit/rehearsal.ps1" ]; then
  scripts="the kit's own"
else
  scripts="this checkout ($(git -C "$here" rev-parse --short=8 HEAD 2>/dev/null || echo '?'))"
  write_kit_scripts "$kit"
fi
echo "   scripts: $scripts"
grep -q "'GatewayInstall'" "$kit/rehearsal.ps1" || die "the kit's rehearsal.ps1 has no action GatewayInstall: the kit is older than this installer"
[ -f "$kit/rig-mode.ps1" ] || die "the kit has no rig-mode.ps1 (test or production): the kit is older than this installer"
# What the kit's scripts and the installer read the mode from.
printf '%s\r\n' "$mode" >"$kit/kit-mode.txt"

# What belongs to the two optional components (their programs, and the scripts that need them);
# everything else that is not in excluded.txt is the gateway's.
answers_files=(prro-webcheck-mirror.exe PrroWebCheckTee.dll webcheck-answer-service-on.cmd webcheck-answer-service-off.cmd
  webcheck-answer-on.cmd webcheck-answer-off.cmd webcheck-answer-status.cmd webcheck-replacement.txt mapping.cmd)
print_files=(print-service.exe print-service.toml print-service-on.cmd print-service-off.cmd
  print-session-on.cmd print-session-off.cmd print-service-fonts-license.txt)
needs() { # <component> <wanted 0|1> <file>...
  local component="$1" wanted="$2" f
  shift 2
  for f in "$@"; do
    if [ "$wanted" = 0 ]; then rm -f "$kit/$f"
    elif [ ! -f "$kit/$f" ]; then die "$f is not in the kit: the component '$component' cannot be packaged (give it, or say --without $component)"
    fi
  done
}
needs answers "$answers" "${answers_files[@]}"
needs print "$print" "${print_files[@]}"
[ "$answers" = 1 ] || echo "   WITHOUT the component 'answers' (--without answers)"
[ "$print" = 1 ] || echo "   WITHOUT the component 'print' (--without print)"

# excluded.txt: patterns, one per line.
excluded=()
while read -r pattern _; do
  pattern="${pattern%$'\r'}"
  case "$pattern" in '' | '#'*) continue ;; esac
  for f in "$kit"/$pattern; do
    [ -f "$f" ] || continue
    excluded+=("$(basename "$f")")
    rm "$f"
  done
done <"$here/excluded.txt"

with_bom_crlf "$here/setup.nsi" "$work/setup.nsi"
with_bom_crlf "$here/installer.ps1" "$work/installer.ps1"
{
  printf '\xEF\xBB\xBF'
  echo "!define VERSION \"$version\""
  echo "!define BUILD \"$build\""
  echo "!define PLATFORM \"$platform\""
  echo "!define MODE \"$mode\""
  echo "!define OUTFILE \"$name\""
  [ "$answers" = 0 ] || echo "!define HAVE_ANSWERS"
  [ "$print" = 0 ] || echo "!define HAVE_PRINT"
} >"$work/defs.nsh"
is_in() { local x="$1" y; shift; for y in "$@"; do [ "$x" != "$y" ] || return 0; done; return 1; }
gateway=() with_answers=() with_print=()
for f in "$kit"/*; do
  f="$(basename "$f")"
  if is_in "$f" "${answers_files[@]}"; then with_answers+=("$f")
  elif is_in "$f" "${print_files[@]}"; then with_print+=("$f")
  else gateway+=("$f")
  fi
done
put() { # <macro> <per-file line> <file>...
  local f macro="$1" how="$2"
  shift 2
  echo "!macro $macro"
  for f in "$@"; do echo "  ${how//@/$f}"; done
  echo "!macroend"
}
{
  printf '\xEF\xBB\xBF'
  put FilesGateway '!insertmacro PutFile "@"' "${gateway[@]}"
  put FilesAnswers '!insertmacro PutFile "@"' ${with_answers[@]+"${with_answers[@]}"}
  put FilesPrint '!insertmacro PutFile "@"' ${with_print[@]+"${with_print[@]}"}
  put DeleteFiles 'Delete "$INSTDIR\@"' "${gateway[@]}" ${with_answers[@]+"${with_answers[@]}"} ${with_print[@]+"${with_print[@]}"}
} >"$work/files.nsh"
[ -z "$keep" ] || cp -r "$work" "$keep"

# ---- build: a warning is an error
if ! "$makensis" -V4 -WX "$work/setup.nsi" >"$work/makensis.log" 2>&1; then
  tail -n 40 "$work/makensis.log" >&2
  die "makensis failed"
fi

# ---- what makensis says it packed, against what the kit has
"$python" - "$work" "$out/$name.txt" "$name" "$build ($target), mode $mode" "$scripts" ${excluded[@]+"${excluded[@]}"} <<'PY'
import hashlib, pathlib, re, sys
work, listing, name, build, scripts, *excluded = sys.argv[1:]
work = pathlib.Path(work)
log = (work / "makensis.log").read_text(encoding="utf-8", errors="replace")
packed = re.findall(r'^File: "([^"]+)"', log, re.M)
kit = {p.name: p for p in (work / "kit").iterdir()}
# Beside the kit's files: the installer's own step script, rig-trust.ps1, rig-mode.ps1 and
# kit-mode.txt (unpacked to a temporary folder, for the installer and the uninstaller) and NSIS's plug-ins and picture.
own = {"installer.ps1"}
aside = [n for n in packed if n not in kit and n not in own]
missing = sorted(set(kit) - set(packed))
strange = sorted(n for n in set(aside) if not n.lower().endswith((".dll", ".bmp", ".ini", ".ico")))
lines = [f"{name}", f"prro {build}", f"scripts: {scripts}", "", f"packaged ({len(kit)} files of the kit):"]
for n in sorted(kit, key=str.lower):
    data = kit[n].read_bytes()
    lines.append(f"  {hashlib.sha256(data).hexdigest()}  {len(data):>10}  {n}")
lines += ["", f"left out ({len(excluded)}, windows/installer/excluded.txt):"]
lines += [f"  {n}" for n in sorted(excluded, key=str.lower)]
lines += ["", "the installer's own: " + ", ".join(sorted(own | set(aside)))]
text = "\n".join(lines) + "\n"
print(text)
if missing or strange:
    sys.exit(f"makensis's list does not match the kit: missing {missing}, unexpected {strange}")
print("makensis's own list matches the kit minus the exclusions")
pathlib.Path(listing).write_text(text, encoding="utf-8")
PY
grep -E '^(Total size|[0-9]+ warning)' "$work/makensis.log" || true
mv "$work/$name" "$out/$name"
echo "== $out/$name ($(wc -c <"$out/$name" | tr -d ' ') bytes, sha256 $(sha256sum "$out/$name" | cut -d' ' -f1))"
