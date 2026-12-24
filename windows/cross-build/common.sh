# Sourced by build-one.sh and build-kit.sh (not run on its own). Sets:
#   here           this folder (windows/cross-build of the checkout)
#   root           the checkout's root: everything is built from the checkout these scripts are in
#   toolchain      the Rust toolchain: $PRRO_TOOLCHAIN, else the channel of rust/rust-toolchain.toml
#   cargo_bin      cargo, a rustup proxy ("+<toolchain>" is given to it): $PRRO_CARGO, else cargo
#                  on PATH, else $HOME/.cargo/bin/cargo (rustup's own place; a non-login shell,
#                  e.g. one started by ssh, often has no ~/.cargo/bin on PATH)
# and die().

die() {
    echo "${0##*/}: $*" >&2
    exit 1
}

here="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
root="$(cd "$here/../.." && pwd)"

# The default place of cargo's target folders: ONE PER CHECKOUT (its folder's name and a short
# hash of its full path). Cargo names a path package's artifacts by its place inside the
# workspace, not by where the checkout is, and judges them fresh by file times — so two
# checkouts building into one target folder take each other's artifacts: a kit built from one
# branch linked a crate built a few minutes earlier from another (2026-12-23; it failed to
# compile, and it need not have).
default_target_root="$HOME/targets/cross-build/$(basename "$root")-$(printf '%s' "$root" | sha256sum | cut -c1-8)"

toolchain="${PRRO_TOOLCHAIN:-$(awk -F'"' '/^channel *=/ { print $2; exit }' "$root/rust/rust-toolchain.toml")}"
[ -n "$toolchain" ] || die "no toolchain: set PRRO_TOOLCHAIN or a channel in rust/rust-toolchain.toml"

if [ -n "${PRRO_CARGO:-}" ]; then
    cargo_bin="$PRRO_CARGO"
elif command -v cargo >/dev/null 2>&1; then
    cargo_bin="$(command -v cargo)"
elif [ -x "$HOME/.cargo/bin/cargo" ]; then
    cargo_bin="$HOME/.cargo/bin/cargo"
else
    die "cargo not found (PATH, \$HOME/.cargo/bin); set PRRO_CARGO"
fi

# These scripts set the target's compiler flags themselves (build-one.sh); flags from the
# environment would replace them silently (cargo takes RUSTFLAGS over a target's rustflags) and
# a release would no longer be what the checkout says.
[ -z "${RUSTFLAGS:-}" ] || die "RUSTFLAGS is set: unset it, these scripts set the flags themselves"
[ -z "${CARGO_ENCODED_RUSTFLAGS:-}" ] || die "CARGO_ENCODED_RUSTFLAGS is set: unset it"
