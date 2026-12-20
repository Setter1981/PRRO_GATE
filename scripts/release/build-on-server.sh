#!/usr/bin/env bash
# The real build transport of `release.sh build` (used when the settings name no BUILD_COMMAND):
# ONE package for ONE target, built on the build server from a clean checkout of ONE commit, and
# copied back here.
#
#   build-on-server.sh <commit, 40 hex> <target triple> <output file>
#
# From the environment (release.sh sets them from its settings):
#   RELEASE_BUILD_HOST     the build server: an ssh host alias
#   RELEASE_BUILD_DIR      a folder on the build server for these builds (made when absent)
#   RELEASE_BUILD_GIT_URL  where the build server fetches the commit from
#   RELEASE_BUILD_PROFILE  release (default) or debug, as windows/cross-build/build-one.sh takes it
#
# On the build server, in RELEASE_BUILD_DIR:
#   repo.git                 a bare clone of RELEASE_BUILD_GIT_URL, fetched every time
#   checkout-<commit>        a worktree of exactly that commit — checked clean before and after
#   out-<commit>/<platform>/prro.exe
#                            what windows/cross-build/build-one.sh OF THAT CHECKOUT made
# Every file of the checkout gets a fresh time before the build: cargo's target folder
# (build-one.sh's default, shared by the platform's builds) judges freshness by file times, and
# a checkout made earlier could otherwise be taken for built.
#
# Exit 0: the package is at <output file> and its SHA-256 equals the one the build server
# printed. Anything else: nothing at <output file>.
set -euo pipefail

[ $# = 3 ] || {
    echo "usage: build-on-server.sh <commit> <target triple> <output file>" >&2
    exit 2
}
commit="$1"
target="$2"
out="$3"
host="${RELEASE_BUILD_HOST:?RELEASE_BUILD_HOST is not set}"
dir="${RELEASE_BUILD_DIR:?RELEASE_BUILD_DIR is not set}"
url="${RELEASE_BUILD_GIT_URL:?RELEASE_BUILD_GIT_URL is not set}"
profile="${RELEASE_BUILD_PROFILE:-release}"
[[ $commit =~ ^[0-9a-f]{40}$ ]] || {
    echo "build-on-server.sh: '$commit' is not a full commit id" >&2
    exit 2
}
case "$target" in
i686-win7-windows-gnu) platform=vista32 ;;
x86_64-pc-windows-gnu) platform=win64 ;;
*)
    echo "build-on-server.sh: no build for target '$target' (windows/cross-build knows vista32, win64)" >&2
    exit 2
    ;;
esac
rm -f -- "$out" "$out.tmp"

# What runs on the build server (bash there; git and the cross-build tools are its own).
remote_script='set -euo pipefail
commit="$1"; platform="$2"; dir="$3"; url="$4"; profile="$5"
mkdir -p "$dir"
cd "$dir"
if [ ! -d repo.git ]; then git clone -q --bare "$url" repo.git; fi
git -C repo.git fetch -q "$url" "+refs/heads/*:refs/heads/*"
git -C repo.git cat-file -e "$commit^{commit}" 2>/dev/null || { echo "commit $commit is not in $url" >&2; exit 1; }
co="$dir/checkout-$commit"
if [ ! -d "$co" ]; then git -C repo.git worktree add -q --detach "$co" "$commit"; fi
clean() { [ "$(git -C "$co" rev-parse HEAD)" = "$commit" ] && [ -z "$(git -C "$co" status --porcelain)" ]; }
clean || { echo "$co is not a clean checkout of $commit" >&2; exit 1; }
find "$co" -path "$co/.git" -prune -o -type f -exec touch {} +
result="$dir/out-$commit/$platform/prro.exe"
mkdir -p "$(dirname "$result")"
PRRO_PROFILE="$profile" bash "$co/windows/cross-build/build-one.sh" "$platform" rust prro prro "$result"
clean || { echo "the checkout $co changed while it was built" >&2; exit 1; }
printf "BUILT %s %s\n" "$(sha256sum "$result" | cut -d" " -f1)" "$result"
'

log="$(mktemp)"
trap 'rm -f -- "$log" "$out.tmp"' EXIT
echo "== $target ($platform, $profile): building $commit on $host in $dir"
rc=0
ssh -o BatchMode=yes -- "$host" bash -s -- "$commit" "$platform" "$dir" "$url" "$profile" \
    <<<"$remote_script" | tee "$log" || rc=$?
[ "$rc" = 0 ] || {
    echo "build-on-server.sh: the build on $host failed (exit $rc)" >&2
    exit 1
}
line="$(grep '^BUILT ' "$log" | tail -1)"
[ -n "$line" ] || {
    echo "build-on-server.sh: the build server did not say what it built" >&2
    exit 1
}
read -r _ remote_sha remote_path <<<"$line"
scp -q -o BatchMode=yes -- "$host:$remote_path" "$out.tmp"
local_sha="$(sha256sum <"$out.tmp" | cut -d' ' -f1)"
[ "$local_sha" = "$remote_sha" ] || {
    echo "build-on-server.sh: the copy's SHA-256 ($local_sha) is not the build server's ($remote_sha)" >&2
    exit 1
}
mv -f -- "$out.tmp" "$out"
echo "== $target: $(stat -c %s "$out") bytes, sha256 $local_sha (copied from $host:$remote_path)"
