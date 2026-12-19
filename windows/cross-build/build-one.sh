#!/usr/bin/env bash
# One Windows program, cross-compiled on Linux from THIS checkout (the one this script is in):
#
#   windows/cross-build/build-one.sh <vista32|win64> <package folder> <package> <binary> [<output.exe>]
#
#   vista32  32-bit old Windows (Vista / 7): target i686-win7-windows-gnu. A tier-3 target: the
#            standard library is built from source (-Zbuild-std, so RUSTC_BOOTSTRAP=1), with the
#            mingw-w64 i686 "posix" compilers, and the Vista stand-ins of vista-shim/shim.c
#            linked in FRONT of the import libraries (-Zpre-link-arg). The result is checked:
#            none of the names Vista lacks or treats differently may be imported from Windows;
#            one that is fails the build (README.md, "The import check").
#   win64    64-bit Windows: target x86_64-pc-windows-gnu, mingw-w64 x86_64.
#
#   <package folder>  relative to the checkout's root (rust = the gateway's workspace,
#                     windows/webcheck-mirror, …) or absolute
#   <package>         the cargo package (-p)
#   <binary>          the binary target (--bin); the program is <binary>.exe, stripped
#   <output.exe>      where the stripped program goes; default <target folder>/out/<binary>.exe
#
# Environment (all optional):
#   PRRO_TARGET_DIR   cargo's target folder; default $HOME/targets/cross-build/<vista32|win64>
#   PRRO_PROFILE      release (default: optimised) or debug
#   PRRO_TOOLCHAIN    the Rust toolchain; default the channel of rust/rust-toolchain.toml
#   PRRO_CARGO        cargo (a rustup proxy); default cargo on PATH, else $HOME/.cargo/bin/cargo
#
# Needs: rustup with that toolchain (vista32: and its rust-src component; win64: and the
# x86_64-pc-windows-gnu target), mingw-w64 (i686 posix / x86_64), git. Nothing is pushed or
# installed. Exit 0 = built and checked, the program is at <output.exe>; anything else = failed,
# and nothing is left at <output.exe>.
set -euo pipefail

# shellcheck source=common.sh
. "$(dirname "${BASH_SOURCE[0]}")/common.sh"

[ $# -ge 4 ] && [ $# -le 5 ] ||
    die "usage: build-one.sh <vista32|win64> <package folder> <package> <binary> [<output.exe>]"
platform="$1"
pkg_dir="$2"
package="$3"
bin="$4"
case "$pkg_dir" in
/*) ;;
*) pkg_dir="$root/$pkg_dir" ;;
esac
[ -f "$pkg_dir/Cargo.toml" ] || die "no Cargo.toml in $pkg_dir"

profile="${PRRO_PROFILE:-release}"
case "$profile" in
release) profile_flag=(--release) ;;
debug) profile_flag=() ;;
*) die "PRRO_PROFILE must be release or debug, not '$profile'" ;;
esac

case "$platform" in
vista32)
    triple=i686-win7-windows-gnu
    cc=i686-w64-mingw32-gcc-posix
    cxx=i686-w64-mingw32-g++-posix
    mingw=i686-w64-mingw32
    ;;
win64)
    triple=x86_64-pc-windows-gnu
    cc=x86_64-w64-mingw32-gcc
    cxx=x86_64-w64-mingw32-g++
    mingw=x86_64-w64-mingw32
    ;;
*) die "platform must be vista32 or win64, not '$platform'" ;;
esac
ar="$mingw-ar"
strip_tool="$mingw-strip"
objdump="$mingw-objdump"
for tool in "$cc" "$cxx" "$ar" "$strip_tool" "$objdump"; do
    command -v "$tool" >/dev/null 2>&1 || die "$tool not found (mingw-w64)"
done

target_dir="${PRRO_TARGET_DIR:-$HOME/targets/cross-build/$platform}"
out="${5:-$target_dir/out/$bin.exe}"
mkdir -p "$target_dir" "$(dirname "$out")"
target_dir="$(cd "$target_dir" && pwd)"
rm -f "$out" "$out.tmp"

tu="${triple//-/_}"
TU="${tu^^}"
export "CARGO_TARGET_${TU}_LINKER=$cc" "CC_${tu}=$cc" "CXX_${tu}=$cxx" "AR_${tu}=$ar"
# The gateway's queries are checked against rust/.sqlx, never against a database.
export SQLX_OFFLINE=true
cargo_args=(build "${profile_flag[@]}" --locked --target "$triple" -p "$package" --bin "$bin"
    --target-dir "$target_dir")

if [ "$platform" = vista32 ]; then
    # The stand-ins, compiled with the line they were proven with. The object is named by its
    # own SHA-256: its path is in the target's flags, so a changed object (a changed shim.c or
    # compiler) changes the flags and cargo links again; cargo does not watch the file itself.
    shim_dir="$target_dir/vista-shim"
    mkdir -p "$shim_dir"
    shim_tmp="$(mktemp "$shim_dir/shim.XXXXXX")"
    "$cc" -O2 -Wall -Wextra -c "$here/vista-shim/shim.c" -o "$shim_tmp" || {
        rm -f "$shim_tmp"
        die "the stand-ins (vista-shim/shim.c) did not compile"
    }
    shim_obj="$shim_dir/shim-$(sha256sum "$shim_tmp" | cut -c1-16).o"
    mv -f "$shim_tmp" "$shim_obj"
    echo "== stand-ins: $shim_obj"
    export RUSTC_BOOTSTRAP=1
    # --cfg has_std: indexmap 1.9's build script probes the sysroot for std; with a std built
    # from source it finds none and drops its default hasher, and tower 0.4 does not compile.
    # -Zpre-link-arg (not -C link-arg): the stand-ins come BEFORE everything, so their names
    # are already defined when the linker reaches the import libraries.
    export "CARGO_TARGET_${TU}_RUSTFLAGS=--cfg has_std -Zpre-link-arg=$shim_obj"
    cargo_args+=(-Zbuild-std=std,panic_abort)
fi

commit="$(git -C "$root" rev-parse --short=8 HEAD 2>/dev/null || echo "not a checkout")"
echo "== $platform $package/$bin ($profile) from $root @ $commit, toolchain $toolchain"
(cd "$pkg_dir" && "$cargo_bin" +"$toolchain" "${cargo_args[@]}")

built="$target_dir/$triple/$profile/$bin.exe"
[ -f "$built" ] || die "cargo finished, but $built is not there"
"$strip_tool" -o "$out.tmp" "$built"

if [ "$platform" = vista32 ]; then
    # The names Vista lacks (TryAcquireSRWLockExclusive, K32GetProcessMemoryInfo) or treats
    # differently (WSASocketW, FindFirstFileExW) must come from the stand-ins, not from Windows.
    vista_names='TryAcquireSRWLockExclusive|K32GetProcessMemoryInfo|WSASocketW|FindFirstFileExW'
    imports="$("$objdump" -p "$out.tmp")" || {
        rm -f "$out.tmp"
        die "$objdump could not read $out.tmp"
    }
    if ! printf '%s\n' "$imports" | grep -q 'DLL Name:'; then
        rm -f "$out.tmp"
        die "no import table read from $out.tmp"
    fi
    count="$(printf '%s\n' "$imports" | grep -c -E "$vista_names" || true)"
    echo "== imports that Vista lacks or treats differently: $count"
    if [ "$count" != 0 ]; then
        printf '%s\n' "$imports" | grep -E "$vista_names" >&2 || true
        rm -f "$out.tmp"
        die "$bin.exe imports $count of them from Windows: the stand-ins were not linked in front"
    fi
fi

mv -f "$out.tmp" "$out"
echo "== $out: $(stat -c %s "$out") bytes, sha256 $(sha256sum "$out" | cut -d' ' -f1)"
