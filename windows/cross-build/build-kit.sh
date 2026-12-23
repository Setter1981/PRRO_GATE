#!/usr/bin/env bash
# The whole site set from THIS checkout's commit, for both platforms:
#
#   windows/cross-build/build-kit.sh [<output root>]          default <output root>: $HOME/kit-out
#
#   vista32/  every program of PROGRAMS for 32-bit old Windows (Vista / 7), with the stand-ins
#   win64/    every program of PROGRAMS for 64-bit Windows
#   (build-one.sh builds each: optimised, stripped; vista32 with the import check)
#
# Output: <output root>/<commit, 8 hex>/{vista32,win64}/<binary>.exe and VERSION.txt — the kit's
# number (the gateway's package version + the commit), the full commit, when, the toolchain,
# and the SHA-256 and size of every file.
#
# A kit names exactly one commit: a checkout with local changes (tracked or new files) is
# refused, and so is one that changed while the kit was built. The kit is assembled in
# <commit>.partial and renamed to <commit> only when every program is built and checked; a kit
# already at <commit> is never overwritten (move it away first). On a failure the rest is still
# built, the failures are listed in <commit>.partial/FAILED.txt, there is no VERSION.txt, exit 1.
#
# With PRRO_TEE_DLL (a built PrroWebCheckTee.dll: this script does not compile it) the kit also
# gets the TEST installers, prro-setup-<version>-<platform>-test.exe with a .txt of what is in each
# (../installer/build.sh; needs NSIS, checked before the build). Without it VERSION.txt says so.
#
# Environment (all optional): PRRO_TARGET_ROOT — cargo's target folders, one per platform
# under it (default $HOME/targets/cross-build/<checkout>: one per checkout, common.sh says
# why); PRRO_TOOLCHAIN, PRRO_CARGO as in build-one.sh.
set -euo pipefail

# The programs of the kit, each built for both platforms:
#   <package folder, from the checkout's root>  <cargo package>  <binary>
PROGRAMS=(
    "rust prro prro"
    "rust print-service print-service"
    "windows/webcheck-mirror prro-webcheck-mirror prro-webcheck-mirror"
    "windows/webcheck-import prro-webcheck-import prro-webcheck-import"
    "windows/maria304-tap maria304-tap maria304-tap"
    "windows/maria304-mirror maria304-mirror maria304-mirror"
)
PLATFORMS=(vista32 win64)

# shellcheck source=common.sh
. "$(dirname "${BASH_SOURCE[0]}")/common.sh"

[ $# -le 1 ] || die "usage: build-kit.sh [<output root>]"
out_root="${1:-$HOME/kit-out}"
target_root="${PRRO_TARGET_ROOT:-$default_target_root}"

git -C "$root" rev-parse --verify -q HEAD >/dev/null || die "$root is not a git checkout"
if [ -n "$(git -C "$root" status --porcelain)" ]; then
    git -C "$root" status --short >&2
    die "REFUSED: $root has local changes - a kit names exactly one commit"
fi
commit_full="$(git -C "$root" rev-parse HEAD)"
commit="$(git -C "$root" rev-parse --short=8 HEAD)"
version="$(awk -F'"' '/^version *=/ { print $2; exit }' "$root/rust/prro/Cargo.toml")"
[ -n "$version" ] || die "no version in rust/prro/Cargo.toml"

# The installers' own needs, asked now and not after an hour of building.
tee_dll="${PRRO_TEE_DLL:-}"
if [ -n "$tee_dll" ]; then
    [ -f "$tee_dll" ] || die "PRRO_TEE_DLL: no such file: $tee_dll"
    [ -x "${NSIS_HOME:-$HOME/opt/nsis}/usr/bin/makensis" ] || command -v makensis >/dev/null 2>&1 ||
        die "PRRO_TEE_DLL is set but NSIS is not here (NSIS_HOME, \$HOME/opt/nsis or makensis on PATH)"
fi

mkdir -p "$out_root"
out_root="$(cd "$out_root" && pwd)"
case "$out_root/" in
"$root"/*) die "the output root $out_root is inside the checkout: the kit would make it dirty" ;;
esac
kit="$out_root/$commit"
partial="$kit.partial"
[ ! -e "$kit" ] || die "$kit is already there: a kit is never overwritten - move it away first"
rm -rf "$partial"
mkdir -p "${PLATFORMS[@]/#/$partial/}"

echo "== kit $version+$commit from $root -> $kit ($(date -u +%H:%M:%S))"
failed=()
for platform in "${PLATFORMS[@]}"; do
    for program in "${PROGRAMS[@]}"; do
        read -r pkg_dir package bin <<<"$program"
        echo
        echo "== $platform $bin"
        if ! PRRO_TARGET_DIR="$target_root/$platform" \
            bash "$here/build-one.sh" "$platform" "$pkg_dir" "$package" "$bin" \
            "$partial/$platform/$bin.exe"; then
            failed+=("$platform $bin")
        fi
    done
done

if [ -n "$tee_dll" ] && [ "${#failed[@]}" -eq 0 ]; then
    for platform in "${PLATFORMS[@]}"; do
        echo
        echo "== $platform installer"
        bash "$here/../installer/build.sh" --kit "$partial/$platform" --dll "$tee_dll" --out "$partial" ||
            failed+=("$platform installer")
    done
fi

# The checkout must still be the commit the kit is named after.
if [ "$(git -C "$root" rev-parse HEAD)" != "$commit_full" ] ||
    [ -n "$(git -C "$root" status --porcelain)" ]; then
    failed+=("the checkout changed while the kit was built")
fi

echo
if [ "${#failed[@]}" -ne 0 ]; then
    printf '%s\n' "${failed[@]}" >"$partial/FAILED.txt"
    echo "== FAILED ($(date -u +%H:%M:%S)): ${#failed[@]} - see $partial/FAILED.txt"
    printf '   %s\n' "${failed[@]}"
    exit 1
fi

rustc_bin="$(dirname "$cargo_bin")/rustc"
rustc_version="$("$rustc_bin" +"$toolchain" -V 2>/dev/null || echo "rustc $toolchain")"
{
    echo "kit $version+$commit"
    echo "commit $commit_full"
    echo "built $(date -u +%Y-%m-%dT%H:%M:%SZ)"
    echo "toolchain $rustc_version; mingw-w64 gcc $(i686-w64-mingw32-gcc-posix -dumpversion) (i686), $(x86_64-w64-mingw32-gcc -dumpversion) (x86_64)"
    echo
    echo "[installers]"
    if [ -n "$tee_dll" ]; then
        (cd "$partial" && sha256sum prro-setup-*.exe)
        echo "PrroWebCheckTee.dll given to them: $(sha256sum "$tee_dll" | cut -d' ' -f1)"
    else
        echo "none: PRRO_TEE_DLL was not set"
    fi
    for platform in "${PLATFORMS[@]}"; do
        echo
        echo "[$platform]"
        for f in "$partial/$platform"/*.exe; do
            [ -f "$f" ] || continue
            printf '%s  %10s  %s\n' "$(sha256sum "$f" | cut -d' ' -f1)" "$(stat -c %s "$f")" "$(basename "$f")"
        done
    done
} >"$partial/VERSION.txt"
mv "$partial" "$kit"
cat "$kit/VERSION.txt"
echo "== done ($(date -u +%H:%M:%S)) -> $kit"
