#!/usr/bin/env bash
# TEETH for the release sequence (scripts/release/release.sh, lib.sh, build-on-server.sh).
#
# Every case drives the REAL scripts, copied into a throwaway fixture: a "repository" folder
# (for the inside-the-repository rules), a bare upstream git repository with a main branch and a
# side branch (the ancestor check fetches from it), a folder standing for the updates server,
# and throwaway release keys made by the REAL update_sign — a test-support build, whose `verify`
# takes the rehearsal root PRRO_TEST_RELEASE_ROOT (the settings' TEST_TRUST_ROOT). Only the
# transports are stand-ins, first on PATH:
#   ssh         runs the command HERE with sh, as the server's shell would (it can corrupt an
#               upload, or be down)
#   scp         copies host:path from here
#   curl        serves the updates folder as the web server's container does: its root is the
#               folder, a relative link is followed only inside it, an absolute one not at all; it
#               can corrupt a file; it refuses to follow a redirect and a call without
#               --proto =https
#   fake-build  the build stand-in BUILD_COMMAND names (a known file per commit and target)
#
# A case passes only if the exit code AND the printed reason match (a RED for the wrong reason
# is a false tooth). The CANARIES at the end each change one rule's line in a copy of the
# scripts (the lines that end in `# rule:<name>`) and show the named check go RED — run with
# every normal run, so a rule whose test stopped biting fails here.
#
# Run: UPDATE_SIGN=<a test-support build of update_sign> bash scripts/release/teeth.sh
#      (cargo build -p prro --example update_sign --features test-support --locked — this
#      script runs no cargo itself). TEETH_ONLY=<word> runs only the cases and canaries whose
#      name has it.
set -euo pipefail

REAL_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd -P)"
TOOL="${UPDATE_SIGN:-}"
ONLY="${TEETH_ONLY:-}"
PASS=0
FAILED=0
CANARY=0
RED_CHECKS=()
RED_OUT=""
RC=0
OUT=""
R=""

[ -n "$TOOL" ] && [ -x "$TOOL" ] || {
    echo "teeth.sh: set UPDATE_SIGN to a test-support build of update_sign" >&2
    echo "  (cargo build -p prro --example update_sign --features test-support --locked)" >&2
    exit 2
}
TOOL="$(cd "$(dirname "$TOOL")" && pwd -P)/$(basename "$TOOL")"

WORK="$(mktemp -d "${TMPDIR:-/tmp}/relseq-teeth.XXXXXX")"
trap 'rm -rf -- "$WORK"' EXIT
ALL_OUT="$WORK/all-output.log"
: >"$ALL_OUT"
BIN="$WORK/bin"
mkdir -p "$BIN" "$WORK/keys"
T1=i686-win7-windows-gnu
T2=x86_64-pc-windows-gnu

# ── stand-ins ─────────────────────────────────────────────────────────────────────────────

cat >"$BIN/ssh" <<'STUB'
#!/usr/bin/env bash
# ssh stand-in: the command runs HERE, with sh, as the server's shell would run it.
while [ $# -gt 0 ]; do
    case "$1" in
    -o | -p | -i | -F | -l) shift 2 ;;
    --) shift; break ;;
    -*) shift ;;
    *) break ;;
    esac
done
host="$1"
shift
if [ "${TEETH_SSH_DOWN:-0}" = 1 ]; then
    echo "ssh: connect to host $host port 22: Connection refused" >&2
    exit 255
fi
cmd="$*"
printf '%s\t%s\n' "$host" "$cmd" >>"${TEETH_SSH_LOG:-/dev/null}"
rc=0
sh -c "$cmd" || rc=$?
# A server that stores what it is sent wrongly (the remote hash check must catch it).
if [ -n "${TEETH_CORRUPT_UPLOAD:-}" ]; then
    case "$cmd" in
    *"cat > '"*"/$TEETH_CORRUPT_UPLOAD'")
        f="${cmd##*cat > \'}"
        f="${f%\'}"
        printf 'X' >>"$f"
        ;;
    esac
fi
exit "$rc"
STUB

cat >"$BIN/scp" <<'STUB'
#!/usr/bin/env bash
# scp stand-in: host:path is a path here.
args=()
while [ $# -gt 0 ]; do
    case "$1" in
    -o) shift 2 ;;
    --) shift ;;
    -*) shift ;;
    *) args+=("$1"); shift ;;
    esac
done
printf 'scp\t%s\n' "${args[*]}" >>"${TEETH_SSH_LOG:-/dev/null}"
exec cp -- "${args[0]#*:}" "${args[1]}"
STUB

cat >"$BIN/curl" <<'STUB'
#!/usr/bin/env bash
# curl stand-in: https://updates.example.org/<path> is <path> in $TEETH_SERVED_ROOT, served as
# the web server's container serves its bind-mounted folder.
out="" wfmt="" url="" proto=""
while [ $# -gt 0 ]; do
    case "$1" in
    --output | -o) out="$2"; shift 2 ;;
    --write-out | -w) wfmt="$2"; shift 2 ;;
    --proto) proto="$2"; shift 2 ;;
    --max-redirs | --connect-timeout | --max-time) shift 2 ;;
    -L | --location | --location-trusted)
        echo "curl stand-in: asked to follow redirects; a gateway follows none" >&2
        exit 2 ;;
    --fail | --silent | --show-error | -f | -s | -S) shift ;;
    -*) echo "curl stand-in: unexpected option $1" >&2; exit 2 ;;
    *) url="$1"; shift ;;
    esac
done
[ "$proto" = "=https" ] || { echo "curl stand-in: called without --proto =https" >&2; exit 2; }
printf '%s\n' "$url" >>"${TEETH_CURL_LOG:-/dev/null}"
answer() { [ -z "$wfmt" ] || printf '%s' "$1"; }
notfound() {
    answer 404
    echo "curl: (22) The requested URL returned error: 404" >&2
    exit 22
}
base="https://updates.example.org/"
case "$url" in
"$base"*) path="${url#"$base"}" ;;
*) echo "curl: (6) Could not resolve host" >&2; exit 6 ;;
esac
root="$(realpath -e -- "$TEETH_SERVED_ROOT")"
cur="$root"
IFS=/ read -r -a parts <<<"$path"
for p in "${parts[@]}"; do
    case "$p" in '' | .) continue ;; ..) notfound ;; esac
    next="$cur/$p"
    if [ -L "$next" ]; then
        link="$(readlink -- "$next")"
        # Inside the container the folder is mounted elsewhere: an absolute link names nothing.
        case "$link" in /*) notfound ;; esac
        next="$(realpath -m -- "$cur/$link")"
        case "$next/" in "$root"/*) ;; *) notfound ;; esac
    fi
    cur="$next"
done
[ -f "$cur" ] || notfound
cp -- "$cur" "$out"
if [ -n "${TEETH_CORRUPT_FETCH:-}" ]; then
    case "$url" in *"/$TEETH_CORRUPT_FETCH") printf 'X' >>"$out" ;; esac
fi
answer 200
STUB

cat >"$BIN/fake-build" <<'STUB'
#!/usr/bin/env bash
# The build stand-in: <commit> <target> <output file> -> a known package.
[ "${TEETH_BUILD_FAIL:-0}" = 1 ] && { echo "fake-build: the build failed" >&2; exit 1; }
{ printf 'fake package of %s at %s\n' "$2" "$1"; head -c 4096 /dev/zero | tr '\0' 'p'; } >"$3"
echo "fake-build: $2 at $1 -> $3"
STUB
chmod +x "$BIN"/*

# A release tool that signs another version than it is asked for: the manifest must be compared
# with release.json, not trusted.
cat >"$BIN/update_sign_lying" <<STUB
#!/usr/bin/env bash
args=(); prev=""
for a in "\$@"; do
    if [ "\$prev" = --version ]; then args+=(9.9.9); else args+=("\$a"); fi
    prev="\$a"
done
exec "$TOOL" "\${args[@]}"
STUB
chmod +x "$BIN/update_sign_lying"

# ── shared, made once: keys, the upstream repository ───────────────────────────────────────

pub_of() { sed -n 's/^public key: //p'; }
for k in a b c stranger; do
    "$TOOL" keygen --out "$WORK/keys/$k.key" | pub_of >"$WORK/keys/$k.pub"
done
ROOT="$(cat "$WORK/keys/a.pub"),$(cat "$WORK/keys/b.pub"),$(cat "$WORK/keys/c.pub")"
probe="$(PRRO_TEST_RELEASE_ROOT="$ROOT" "$TOOL" verify --manifest /dev/null --sig /dev/null 2>&1 || true)"
case "$probe" in *"trust root: REHEARSAL"*) ;; *)
    echo "teeth.sh: $TOOL is not a test-support build (its verify ignores PRRO_TEST_RELEASE_ROOT):" >&2
    echo "$probe" >&2
    exit 2
    ;;
esac

SEED="$WORK/seed"
git init -q -b main "$SEED"
git -C "$SEED" config user.email t@t
git -C "$SEED" config user.name t
mkdir -p "$SEED/rust/prro" "$SEED/windows/cross-build"
# What the build server's checkout runs: a stand-in for windows/cross-build/build-one.sh.
cat >"$SEED/windows/cross-build/build-one.sh" <<'STUB'
#!/usr/bin/env bash
set -euo pipefail
root="$(cd "$(dirname "$0")/../.." && pwd)"
{ printf 'cross-built %s %s/%s at %s\n' "$1" "$3" "$4" "$(git -C "$root" rev-parse HEAD)"; head -c 2048 /dev/zero | tr '\0' 'x'; } >"$5"
echo "== $5"
STUB
declare -A C
commit_version() {
    printf '[package]\nname = "prro"\nversion = "%s"\nedition = "2021"\n' "$1" >"$SEED/rust/prro/Cargo.toml"
    git -C "$SEED" add -A
    git -C "$SEED" commit -qm "version $1"
    git -C "$SEED" rev-parse HEAD
}
for v in 0.2.1 0.2.2 0.2.3 0.2.4; do C[$v]="$(commit_version "$v")"; done
git -C "$SEED" checkout -q -b side "${C[0.2.2]}"
SIDE="$(commit_version 0.2.9)"
git -C "$SEED" checkout -q main
git init -q --bare -b main "$WORK/upstream.git"
git -C "$SEED" push -q "$WORK/upstream.git" main side

# ── the framework ──────────────────────────────────────────────────────────────────────────

SRC="$REAL_DIR"
EXTRA_ENV=""

# fixture — a fresh case folder R: the scripts of $SRC in R/repo/scripts/release, a clone of the
# upstream, an empty updates folder, local releases, settings (written by settings_file).
fixture() {
    R="$(mktemp -d "$WORK/case.XXXXXX")"
    R="$(cd "$R" && pwd -P)"
    mkdir -p "$R/repo/scripts/release" "$R/server/updates" "$R/local"
    cp "$SRC/release.sh" "$SRC/lib.sh" "$SRC/build-on-server.sh" "$R/repo/scripts/release/"
    cp -a "$WORK/upstream.git" "$R/upstream.git"
    git clone -q "$R/upstream.git" "$R/clone"
    printf 'ok\n' >"$R/server/updates/health"
    EXTRA_ENV=""
    S_KEY_A="$WORK/keys/a.key"
    S_KEY_B="$WORK/keys/b.key"
    S_SERVER=updates-host
    S_TOOL="$TOOL"
    S_BUILD="BUILD_COMMAND=$BIN/fake-build"
    S_URL=https://updates.example.org
    S_EXTRA=""
    settings_file
}

settings_file() {
    cat >"$R/settings" <<EOF
# the teeth fixture's settings
LOCAL_DIR=$R/local
GIT_REPO=$R/clone
$S_BUILD
TARGETS=$T1 $T2
UPDATE_SIGN=$S_TOOL
KEY_A=$S_KEY_A
KEY_B=$S_KEY_B
SERVER=$S_SERVER
SERVER_DIR=$R/server/updates
PUBLIC_URL=$S_URL
CHANNELS=rehearsal canary stable
TEST_TRUST_ROOT=$ROOT
$S_EXTRA
EOF
}

# rs <args> — run release.sh of the fixture; RC, OUT.
rs() {
    local rc=0
    printf '== release.sh %s\n' "$*" >>"$R/ssh.log"
    (
        cd "$R"
        # shellcheck disable=SC2086
        env PATH="$BIN:$PATH" TEETH_SERVED_ROOT="$R/server/updates" TEETH_SSH_LOG="$R/ssh.log" \
            TEETH_CURL_LOG="$R/curl.log" $EXTRA_ENV \
            bash "$R/repo/scripts/release/release.sh" --settings "${SETTINGS_ARG:-$R/settings}" "$@"
    ) >"$R/out" 2>&1 </dev/null || rc=$?
    RC="$rc"
    OUT="$(cat "$R/out")"
    cat "$R/out" >>"$ALL_OUT"
    cat "$R/out" >>"$R/all.out"
}

# The ssh log of the LAST run only.
last_ssh() { awk '/^== release.sh /{buf=""} {buf=buf $0 "\n"} END{printf "%s", buf}' "$R/ssh.log"; }

ok() {
    [ "$CANARY" = 1 ] && return 0
    echo "✅ $1"
    PASS=$((PASS + 1))
}
bad() {
    if [ "$CANARY" = 1 ]; then
        RED_CHECKS+=("$1")
        if [ -z "$RED_OUT" ]; then
            RED_OUT="$(printf '%s\n' "$OUT" | grep -E 'REFUSED|ENVIRONMENT|USAGE|now gives|staged —|signed —|built:' | tail -2 | tr '\n' ' ')"
            [ -n "$RED_OUT" ] || RED_OUT="$(printf '%s\n' "$OUT" | tail -1)"
            RED_OUT="exit $RC: $RED_OUT"
        fi
        return 0
    fi
    echo "❌ $1"
    printf '%s\n' "$OUT" | tail -25 | sed 's/^/    | /'
    FAILED=$((FAILED + 1))
}
# check <name> <command...>
check() {
    local name="$1"
    shift
    if "$@"; then ok "$name"; else bad "$name"; fi
}
rc_is() { [ "$RC" = "$1" ]; }
says() { case "$OUT" in *"$1"*) true ;; *) false ;; esac; }
refused_with() { [ "$RC" = 1 ] && says "$1"; }
ok_with() { [ "$RC" = 0 ] && says "$1"; }
no_file() { [ ! -e "$1" ] && [ ! -L "$1" ]; }

# A setup step that must work; a case stops (and, outside a canary, fails) when it does not.
need_ok() {
    [ "$RC" = 0 ] && return 0
    bad "setup: release.sh $1"
    return 1
}
build_ok() { rs build "${C[$1]}" "$1" && REL="$R/local/$1-${C[$1]:0:12}" && need_ok "build $1"; }
sign_ok() { rs sign "$R/local/$1-${C[$1]:0:12}" && need_ok "sign $1"; }
stage_ok() { rs stage "$R/local/$1-${C[$1]:0:12}" && need_ok "stage $1"; }
publish_ok() { rs publish "$R/local/$1-${C[$1]:0:12}" "$2" && need_ok "publish $1 $2"; }
ready() { build_ok "$1" && sign_ok "$1" && stage_ok "$1"; }
reldir() { printf '%s' "$R/local/$1-${C[$1]:0:12}"; }
# The release folder name on the server of version $1, target $2.
rname() { printf '%s-%s' "$1" "$(sha256sum <"$(reldir "$1")/$2/prro.pkg" | cut -c1-12)"; }

# tree_hash <folder> — names, kinds, modes, sizes, link targets and contents (not times).
tree_hash() {
    (
        cd "$1"
        find . -printf '%p %y %m %s %l\n' | LC_ALL=C sort
        find . -type f -exec sha256sum {} + | LC_ALL=C sort
    ) | sha256sum | cut -d' ' -f1
}

# place_release <target> <version> <issued_at> — a release folder put on the server by hand, its
# manifest made here (the publish checks read the current release's version and issued_at).
place_release() {
    local t="$1" v="$2" when="$3" d name
    name="$v-$(printf '%s' "$v$t" | sha256sum | cut -c1-12)"
    d="$R/server/updates/releases/$t/$name"
    mkdir -p "$d"
    printf 'placed\n' >"$d/prro.pkg"
    cat >"$d/manifest.json" <<EOF
{
  "schema_version": 1,
  "version": "$v",
  "urgency": "normal",
  "package_url": "prro.pkg",
  "package_size": 7,
  "package_sha256": "$(sha256sum <"$d/prro.pkg" | cut -d' ' -f1)",
  "issued_at": "$when",
  "notes": "",
  "target": "$t"
}
EOF
    printf 'ed25519 %0128d\n' 0 >"$d/manifest.json.sig"
    cp "$d/manifest.json.sig" "$d/manifest.json.sig2"
    PLACED="$name"
}
link_channel() { # link_channel <channel> <target> <release name>
    mkdir -p "$R/server/updates/channels/$1"
    ln -sfn "../../releases/$2/$3" "$R/server/updates/channels/$1/$2"
}
link_of() { readlink "$R/server/updates/channels/$1/$2" 2>/dev/null || true; }
first_upload_is_package() { awk '/cat > /' "$R/ssh.log" | head -1 | grep -q "/prro.pkg'\$"; }

# key_leaks <file> — does the file hold any throwaway key's private bytes (hex), the whole file
# (hex), or its base64 — also as `base64` prints it, wrapped: characters 24..63 encode bytes
# 18..47, private seed bytes only, and sit on the first line of the wrapped form too.
key_leaks() {
    local k seed full b64
    for k in a b c stranger; do
        seed="$(od -An -v -tx1 -j16 -N32 "$WORK/keys/$k.key" | tr -d ' \n')"
        full="$(od -An -v -tx1 "$WORK/keys/$k.key" | tr -d ' \n')"
        b64="$(base64 -w0 "$WORK/keys/$k.key")"
        [ "${#seed}" = 64 ] && [ "${#b64}" -ge 64 ] || return 0 # cannot tell: count as leaking
        if grep -qiF -e "$seed" -e "$full" "$1" || grep -qF -e "$b64" -e "${b64:24:40}" "$1"; then
            return 0
        fi
    done
    return 1
}

# ── cases: settings, before anything else ──────────────────────────────────────────────────

t_settings_missing() {
    fixture
    SETTINGS_ARG="$R/nowhere/settings" rs status
    check "settings file missing -> usage (2), says to make one from settings.example" \
        bash -c '[ "$1" = 2 ] && case "$2" in *"no settings file"*settings.example*) true ;; *) false ;; esac' _ "$RC" "$OUT"
}

t_settings_in_repo() {
    fixture
    cp "$R/settings" "$R/repo/settings"
    SETTINGS_ARG="$R/repo/settings" rs build "${C[0.2.2]}" 0.2.2
    check "settings file inside the repository -> refused (1)" refused_with "is inside the repository"
    check "...before anything else: no fetch, no release folder" \
        bash -c '[ ! -e "$1/clone/.git/FETCH_HEAD" ] && [ -z "$(ls -A "$1/local")" ]' _ "$R"
}

t_settings_unknown_key() {
    fixture
    S_EXTRA="SERVR=typo"
    settings_file
    rs status
    check "an unknown setting -> usage (2), named" bash -c '[ "$1" = 2 ] && case "$2" in *"unknown setting SERVR"*) true ;; *) false ;; esac' _ "$RC" "$OUT"
}

t_key_in_repo() {
    fixture
    cp "$WORK/keys/a.key" "$R/repo/a.key"
    S_KEY_A="$R/repo/a.key"
    settings_file
    rs build "${C[0.2.2]}" 0.2.2
    check "a key path inside the repository -> refused (1)" refused_with "KEY_A ($R/repo/a.key) is inside $R/repo"
    check "...before anything else: no fetch, no release folder" \
        bash -c '[ ! -e "$1/clone/.git/FETCH_HEAD" ] && [ -z "$(ls -A "$1/local")" ]' _ "$R"
}

t_key_in_release_folder() {
    fixture
    build_ok 0.2.2 || return 0
    cp "$WORK/keys/b.key" "$REL/b.key"
    S_KEY_B="$REL/b.key"
    settings_file
    rs sign "$REL"
    check "a key path inside a release folder -> refused (1)" refused_with "KEY_B ($REL/b.key) is inside"
    check "...and nothing was signed" no_file "$REL/$T1/manifest.json"
}

t_test_root_fenced() {
    fixture
    S_URL=https://updates.example.net
    settings_file
    rs status
    check "a test trust root with an address that is not example.org -> refused (1)" refused_with "is not an example.org address"
}

t_no_xtrace() {
    check "no script of the sequence turns on xtrace (it would print what it runs)" \
        bash -c '! grep -nE "set -[a-z]*x|xtrace|BASH_XTRACEFD" "$1/release.sh" "$1/lib.sh" "$1/build-on-server.sh"' _ "$REAL_DIR"
}

# ── cases: build ───────────────────────────────────────────────────────────────────────────

t_build_ok() {
    fixture
    rs build "${C[0.2.2]}" 0.2.2
    local rel
    rel="$(reldir 0.2.2)"
    check "build of a commit on main with its version -> done (0)" ok_with "built: $rel"
    check "...release.json records commit, version, and per target size and SHA-256 of the package" bash -c '
        rj="$1/release.json"; grep -q "\"commit\": \"$2\"" "$rj" && grep -q "\"version\": \"0.2.2\"" "$rj" || exit 1
        for t in "$3" "$4"; do
            s="$(stat -c %s "$1/$t/prro.pkg")"; h="$(sha256sum < "$1/$t/prro.pkg" | cut -d" " -f1)"
            grep -qF "{\"target\": \"$t\", \"file\": \"$t/prro.pkg\", \"size\": $s, \"sha256\": \"$h\"}" "$rj" || exit 1
            grep -q "fake package of $t at $2" "$1/$t/prro.pkg" || exit 1
        done' _ "$rel" "${C[0.2.2]}" "$T1" "$T2"
    local before
    before="$(tree_hash "$R/local")"
    rs build "${C[0.2.2]}" 0.2.2
    check "build again -> already built (0), nothing changed" \
        bash -c '[ "$1" = 0 ] && case "$2" in *"already built"*) true ;; *) false ;; esac && [ "$3" = "$4" ]' _ "$RC" "$OUT" "$before" "$(tree_hash "$R/local")"
}

t_build_not_on_main() {
    fixture
    rs build "$SIDE" 0.2.9
    check "build refuses a commit not on main (a side branch) (1)" refused_with "is not on origin/main"
    check "...and makes no release folder" bash -c '[ -z "$(ls -A "$1")" ]' _ "$R/local"
}

t_build_wrong_version() {
    fixture
    rs build "${C[0.2.2]}" 0.2.3
    check "build refuses a version the commit's Cargo.toml does not say (1)" refused_with "says version '0.2.2', not 0.2.3"
}

t_build_usage() {
    fixture
    rs build "${C[0.2.2]:0:12}" 0.2.2
    check "build of a short commit id -> usage (2)" rc_is 2
    rs build "${C[0.2.2]}" v0.2.2
    check "build of a version not MAJOR.MINOR.PATCH -> usage (2)" rc_is 2
}

t_build_fresh_fetch() {
    fixture
    # A commit merged to main AFTER the clone was made: only a fresh fetch knows it.
    local late
    git clone -q "$R/upstream.git" "$R/later"
    git -C "$R/later" config user.email t@t
    git -C "$R/later" config user.name t
    sed -i 's/^version = .*/version = "0.2.7"/' "$R/later/rust/prro/Cargo.toml"
    git -C "$R/later" commit -qam "version 0.2.7"
    git -C "$R/later" push -q origin main
    late="$(git -C "$R/later" rev-parse HEAD)"
    rs build "$late" 0.2.7
    check "build fetches main first: a commit merged after the clone was made builds (0)" ok_with "built:"
}

t_build_fails() {
    fixture
    EXTRA_ENV="TEETH_BUILD_FAIL=1"
    rs build "${C[0.2.2]}" 0.2.2
    check "a failed build -> environment (3), no release folder" \
        bash -c '[ "$1" = 3 ] && [ ! -e "$2" ]' _ "$RC" "$(reldir 0.2.2)"
}

t_build_on_server() {
    fixture
    S_BUILD="BUILD_HOST=build-host
BUILD_DIR=$R/buildsrv
BUILD_GIT_URL=$R/upstream.git"
    settings_file
    rs build "${C[0.2.3]}" 0.2.3
    local rel
    rel="$(reldir 0.2.3)"
    check "build through build-on-server.sh (ssh to the build server, scp back) -> done (0)" ok_with "built: $rel"
    check "...the package is what build-one.sh of a clean checkout of THAT commit made" bash -c '
        grep -q "^cross-built vista32 prro/prro at $2" "$1/$3/prro.pkg" && grep -q "^cross-built win64 prro/prro at $2" "$1/$4/prro.pkg" &&
        [ -z "$(git -C "$5/checkout-$2" status --porcelain)" ]' _ "$rel" "${C[0.2.3]}" "$T1" "$T2" "$R/buildsrv"
    check "...run on the build server as: bash -s -- <commit> <platform> ..." \
        grep -qF "bash -s -- ${C[0.2.3]} win64 $R/buildsrv" "$R/ssh.log"
}

# ── cases: sign ────────────────────────────────────────────────────────────────────────────

t_sign_ok() {
    fixture
    build_ok 0.2.2 || return 0
    rs sign "$REL"
    check "sign -> done (0): A signs, B countersigns, two distinct keys verify" ok_with "2 distinct keys of the trust root verify"
    check "...the manifest says what build recorded" bash -c '
        for t in "$2" "$3"; do
            m="$1/$t/manifest.json"; h="$(sha256sum < "$1/$t/prro.pkg" | cut -d" " -f1)"
            grep -q "^  \"version\": \"0.2.2\"," "$m" && grep -q "^  \"target\": \"$t\"" "$m" && grep -q "^  \"package_sha256\": \"$h\"," "$m" &&
            grep -q "^  \"package_url\": \"prro.pkg\"," "$m" && [ -s "$1/$t/manifest.json.sig2" ] || exit 1
        done' _ "$REL" "$T1" "$T2"
    check "...no key file's content in what it printed" bash -c '! key_leaks "$1"' _ "$R/all.out"
    local before
    before="$(tree_hash "$REL")"
    rs sign "$REL"
    check "sign again -> already signed (0), nothing changed" \
        bash -c '[ "$1" = 0 ] && case "$2" in *"already signed"*) true ;; *) false ;; esac && [ "$3" = "$4" ]' _ "$RC" "$OUT" "$before" "$(tree_hash "$REL")"
}

t_sign_one_key() {
    fixture
    build_ok 0.2.2 || return 0
    S_KEY_B="$WORK/keys/stranger.key"
    settings_file
    rs sign "$REL"
    check "sign refuses when verify says fewer than two keys (B is no key of the root) (1)" refused_with "update_sign verify refused it"
    check "...and keeps nothing: no manifest, no signing folder left" \
        bash -c '[ ! -e "$1/$2/manifest.json" ] && [ -z "$(ls -A "$1/$2" | grep -v "^prro.pkg$")" ]' _ "$REL" "$T1"
}

t_sign_same_key_twice() {
    fixture
    build_ok 0.2.2 || return 0
    cp "$WORK/keys/a.key" "$WORK/keys/a-copy.key"
    S_KEY_B="$WORK/keys/a-copy.key"
    settings_file
    rs sign "$REL"
    check "sign refuses one key twice (B is a copy of A) (1)" refused_with "update_sign verify refused it"
    rm -f "$WORK/keys/a-copy.key"
}

t_sign_manifest_mismatch() {
    fixture
    build_ok 0.2.2 || return 0
    S_TOOL="$BIN/update_sign_lying"
    settings_file
    rs sign "$REL"
    check "sign refuses a manifest that does not say what release.json recorded (1)" \
        refused_with "the manifest does not say what build recorded in release.json: version 9.9.9"
    check "...and keeps nothing" no_file "$REL/$T1/manifest.json"
}

t_sign_package_changed() {
    fixture
    build_ok 0.2.2 || return 0
    printf 'tampered' >>"$REL/$T1/prro.pkg"
    rs sign "$REL"
    check "sign refuses a package changed after build (its manifest is not release.json's) (1)" \
        refused_with "the manifest does not say what build recorded in release.json: package_size"
}

t_sign_issued_not_later() {
    fixture
    build_ok 0.2.2 || return 0
    place_release "$T1" 0.2.1 2099-01-01T00:00:00+00:00
    link_channel stable "$T1" "$PLACED"
    rs sign "$REL"
    check "sign refuses an issued_at not later than a channel's current release (1)" \
        refused_with "not later than 2099-01-01T00:00:00+00:00"
    check "...and keeps nothing" no_file "$REL/$T1/manifest.json"
}

t_sign_unbuilt_and_partial() {
    fixture
    rs sign "$R/local/0.2.2-${C[0.2.2]:0:12}"
    check "sign of a release folder build did not make -> refused (1), says to build" refused_with "run first: release.sh build"
    build_ok 0.2.2 || return 0
    printf '{}' >"$REL/$T1/manifest.json"
    rs sign "$REL"
    check "an unfinished sign (some signed files only) -> refused (1), says what to remove" refused_with "an unfinished sign"
    check "...and leaves the file as it was" bash -c '[ "$(cat "$1")" = "{}" ]' _ "$REL/$T1/manifest.json"
}

t_tool_missing() {
    fixture
    build_ok 0.2.2 || return 0
    S_TOOL="$R/no-such-tool"
    settings_file
    rs sign "$REL"
    check "update_sign missing -> environment (3)" rc_is 3
}

# ── cases: stage ───────────────────────────────────────────────────────────────────────────

t_stage_ok() {
    fixture
    build_ok 0.2.2 && sign_ok 0.2.2 || return 0
    rs stage "$REL"
    local n1 n2
    n1="$(rname 0.2.2 "$T1")"
    n2="$(rname 0.2.2 "$T2")"
    check "stage -> done (0); the staged address answers; no channel points at it" ok_with "no channel points at it"
    check "...releases/<target>/<version>-<sha12>/ holds the four files, equal to the signed ones" bash -c '
        for f in prro.pkg manifest.json manifest.json.sig manifest.json.sig2; do
            cmp -s "$1/releases/$3/$4/$f" "$2/$3/$f" && cmp -s "$1/releases/$5/$6/$f" "$2/$5/$f" || exit 1
        done
        [ ! -e "$1/channels" ]' _ "$R/server/updates" "$REL" "$T1" "$n1" "$T2" "$n2"
    check "...uploaded the package first" first_upload_is_package
    local before
    before="$(tree_hash "$R/server/updates")"
    rs stage "$REL"
    check "stage again -> already staged (0), nothing written on the server" \
        bash -c '[ "$1" = 0 ] && case "$2" in *"already staged"*) true ;; *) false ;; esac && [ "$3" = "$4" ] &&
            ! printf "%s" "$5" | grep -qE "cat > |mkdir "' _ "$RC" "$OUT" "$before" "$(tree_hash "$R/server/updates")" "$(last_ssh)"
}

t_stage_before_sign() {
    fixture
    build_ok 0.2.2 || return 0
    rs stage "$REL"
    check "stage of an unsigned release -> refused (1), says to sign" refused_with "the release is not signed"
    check "...nothing on the server" bash -c '[ ! -e "$1/releases" ]' _ "$R/server/updates"
}

t_stage_existing_folder() {
    fixture
    build_ok 0.2.2 && sign_ok 0.2.2 || return 0
    local d before
    d="$R/server/updates/releases/$T1/$(rname 0.2.2 "$T1")"
    mkdir -p "$d"
    for f in prro.pkg manifest.json manifest.json.sig manifest.json.sig2; do printf 'another %s\n' "$f" >"$d/$f"; done
    before="$(tree_hash "$d")"
    rs stage "$REL"
    check "stage refuses an existing release folder (1)" refused_with "is already on the server, and it is not this release's finished stage"
    check "...and leaves it exactly as it was" bash -c '[ "$1" = "$2" ]' _ "$before" "$(tree_hash "$d")"
}

t_stage_interrupted() {
    fixture
    build_ok 0.2.2 && sign_ok 0.2.2 || return 0
    local d before
    d="$R/server/updates/releases/$T1/$(rname 0.2.2 "$T1")"
    mkdir -p "$d"
    cp "$REL/$T1/prro.pkg" "$d/prro.pkg"
    before="$(tree_hash "$d")"
    rs stage "$REL"
    check "an interrupted stage (an incomplete release folder) -> refused (1), says to remove it by hand" \
        bash -c '[ "$1" = 1 ] && case "$2" in *"is already on the server, and it is not this release"*"remove it by hand"*) true ;; *) false ;; esac' _ "$RC" "$OUT"
    check "...never completed in place, never deleted" bash -c '[ "$1" = "$2" ] && [ "$(ls "$3")" = prro.pkg ]' _ "$before" "$(tree_hash "$d")" "$d"
}

t_stage_remote_hash() {
    fixture
    build_ok 0.2.2 && sign_ok 0.2.2 || return 0
    EXTRA_ENV="TEETH_CORRUPT_UPLOAD=manifest.json"
    rs stage "$REL"
    check "stage refuses when the server's SHA-256 differs (a corrupted upload) (1)" refused_with "the SHA-256 on the server differs from this PC's"
    check "...and records no stage" no_file "$REL/$T1/staged.txt"
}

t_stage_fetch_back() {
    fixture
    build_ok 0.2.2 && sign_ok 0.2.2 || return 0
    EXTRA_ENV="TEETH_CORRUPT_FETCH=prro.pkg"
    rs stage "$REL"
    check "stage refuses a file fetched back over https that differs (the package) (1)" refused_with "prro.pkg fetched back from"
    check "...and records no stage" no_file "$REL/$T1/staged.txt"
    fixture
    build_ok 0.2.2 && sign_ok 0.2.2 || return 0
    EXTRA_ENV="TEETH_CORRUPT_FETCH=manifest.json"
    rs stage "$REL"
    check "stage refuses a manifest fetched back that differs (1)" refused_with "manifest.json fetched back from"
}

t_stage_version_once() {
    fixture
    build_ok 0.2.2 && sign_ok 0.2.2 || return 0
    place_release "$T1" 0.2.2 2026-01-01T00:00:00+00:00
    rs stage "$REL"
    check "stage refuses a version already on the server as another release (1)" refused_with "is already on the server as another release"
}

t_server_down() {
    fixture
    build_ok 0.2.2 && sign_ok 0.2.2 || return 0
    EXTRA_ENV="TEETH_SSH_DOWN=1"
    rs stage "$REL"
    check "the server not answering over ssh -> environment (3)" bash -c '[ "$1" = 3 ] && case "$2" in *"did not answer over ssh"*) true ;; *) false ;; esac' _ "$RC" "$OUT"
}

t_local_server() {
    fixture
    S_SERVER=local
    settings_file
    ready 0.2.2 && publish_ok 0.2.2 rehearsal || return 0
    rs status
    check "SERVER=local (a folder here): build, sign, stage, publish, status all done" ok_with "rehearsal  $T2  0.2.2"
}

# ── cases: publish ─────────────────────────────────────────────────────────────────────────

t_publish_unstaged() {
    fixture
    build_ok 0.2.2 && sign_ok 0.2.2 || return 0
    rs publish "$REL" rehearsal
    check "publish refuses an unstaged release (1)" refused_with "this release is not staged"
    check "...no link made" bash -c '[ ! -e "$1/channels" ]' _ "$R/server/updates"
}

t_publish_new_channel() {
    fixture
    ready 0.2.2 || return 0
    local before n1
    n1="$(rname 0.2.2 "$T1")"
    before="$(tree_hash "$R/server/updates/releases")"
    rs publish "$REL" rehearsal
    check "publish to a channel that does not exist yet creates it (0)" ok_with "channel rehearsal now gives $n1"
    check "...a RELATIVE link to the release folder" bash -c '[ "$1" = "../../releases/$2/$3" ]' _ "$(link_of rehearsal "$T1")" "$T1" "$n1"
    check "...checked through the channel over https" grep -q "^https://updates.example.org/channels/rehearsal/$T1/manifest.json.sig2$" "$R/curl.log"
    check "...publish wrote nothing inside releases/" bash -c '[ "$1" = "$2" ]' _ "$before" "$(tree_hash "$R/server/updates/releases")"
    local whole
    whole="$(tree_hash "$R/server/updates")"
    rs publish "$REL" rehearsal
    check "publish again -> already (0), nothing switched" \
        bash -c '[ "$1" = 0 ] && case "$2" in *"already gives this release"*) true ;; *) false ;; esac && [ "$3" = "$4" ] &&
            ! printf "%s" "$5" | grep -q "ln -s"' _ "$RC" "$OUT" "$whole" "$(tree_hash "$R/server/updates")" "$(last_ssh)"
    rs publish "$REL" stabel
    check "publish to a channel not in the settings -> usage (2)" rc_is 2
}

t_publish_lower() {
    fixture
    ready 0.2.3 && ready 0.2.2 && publish_ok 0.2.3 rehearsal || return 0
    local link
    link="$(link_of rehearsal "$T1")"
    rs publish "$(reldir 0.2.2)" rehearsal
    check "publish refuses a lower version (1)" refused_with "version 0.2.2 is not higher than 0.2.3"
    check "...the link is unchanged" bash -c '[ "$1" = "$2" ]' _ "$link" "$(link_of rehearsal "$T1")"
}

t_publish_equal() {
    fixture
    ready 0.2.2 || return 0
    # Another release of the same version became the channel's current after this one was staged.
    place_release "$T1" 0.2.2 2026-01-01T00:00:00+00:00
    link_channel rehearsal "$T1" "$PLACED"
    rs publish "$REL" rehearsal
    check "publish refuses an equal version (1)" refused_with "version 0.2.2 is not higher than 0.2.2"
    check "...the link is unchanged, and the other target was not switched either" \
        bash -c '[ "$1" = "../../releases/$2/$3" ] && [ ! -e "$4" ]' _ "$(link_of rehearsal "$T1")" "$T1" "$PLACED" "$R/server/updates/channels/rehearsal/$T2"
}

t_publish_earlier_issued() {
    fixture
    # 0.2.3 is SIGNED before 0.2.2: higher version, earlier issued_at.
    build_ok 0.2.3 && build_ok 0.2.2 && sign_ok 0.2.3 && sign_ok 0.2.2 && stage_ok 0.2.3 && stage_ok 0.2.2 &&
        publish_ok 0.2.2 rehearsal || return 0
    local link
    link="$(link_of rehearsal "$T1")"
    rs publish "$(reldir 0.2.3)" rehearsal
    check "publish refuses a higher version issued earlier than the channel's current (1)" refused_with "not later than"
    check "...the link is unchanged" bash -c '[ "$1" = "$2" ]' _ "$link" "$(link_of rehearsal "$T1")"
}

t_publish_missing_sig2() {
    fixture
    ready 0.2.2 || return 0
    rm "$R/server/updates/releases/$T2/$(rname 0.2.2 "$T2")/manifest.json.sig2"
    rs publish "$REL" rehearsal
    check "publish refuses a staged release missing its .sig2 on the server (1)" refused_with "manifest.json.sig2 is not on the server"
    check "...no link switched, for any target" bash -c '[ ! -e "$1/channels/rehearsal/$2" ] && [ ! -e "$1/channels/rehearsal/$3" ]' _ "$R/server/updates" "$T1" "$T2"
}

t_publish_and_roll_back() {
    fixture
    ready 0.2.2 && ready 0.2.3 && publish_ok 0.2.2 rehearsal || return 0
    local before n2
    n2="$(rname 0.2.2 "$T1")"
    before="$(tree_hash "$R/server/updates/releases")"
    rs publish "$(reldir 0.2.3)" rehearsal
    check "publish of a higher version, issued later -> done (0)" ok_with "channel rehearsal now gives $(rname 0.2.3 "$T1")"
    check "...prints the previous target and the roll-back command" says "to roll back: bash "
    local cmd
    cmd="$(printf '%s\n' "$OUT" | sed -n "s/^release.sh publish: $T1: to roll back: //p")"
    check "...the command names the previous release folder" bash -c 'case "$1" in *" rollback rehearsal $2 $3 ") true ;; *) false ;; esac' _ "$cmd" "$T1" "$n2"
    local rc=0
    (cd "$R" && env PATH="$BIN:$PATH" TEETH_SERVED_ROOT="$R/server/updates" TEETH_SSH_LOG="$R/ssh.log" \
        TEETH_CURL_LOG="$R/curl.log" bash -c "$cmd") >"$R/out" 2>&1 </dev/null || rc=$?
    RC="$rc"
    OUT="$(cat "$R/out")"
    cat "$R/out" >>"$ALL_OUT"
    check "the printed roll-back command works (0): the link points at the previous release again" \
        bash -c '[ "$1" = 0 ] && [ "$2" = "../../releases/$3/$4" ]' _ "$RC" "$(link_of rehearsal "$T1")" "$T1" "$n2"
    local whole
    whole="$(tree_hash "$R/server/updates")"
    rs rollback rehearsal "$T1" "$n2"
    check "roll back again -> already (0), nothing switched" \
        bash -c '[ "$1" = 0 ] && case "$2" in *"already gives"*) true ;; *) false ;; esac && [ "$3" = "$4" ] &&
            ! printf "%s" "$5" | grep -q "ln -s"' _ "$RC" "$OUT" "$whole" "$(tree_hash "$R/server/updates")" "$(last_ssh)"
    rs status
    check "...and status shows the rolled-back version" says "rehearsal  $T1  0.2.2"
    check "...publish, roll back and status wrote nothing inside releases/" bash -c '[ "$1" = "$2" ]' _ "$before" "$(tree_hash "$R/server/updates/releases")"
    rs rollback rehearsal "$T1" "$(rname 0.2.3 "$T1")"
    check "a 'roll back' to a higher version -> refused (1): that is a publish" refused_with "that is no roll back"
}

# The link switch is ONE rename. A reader resolves the channel's path once per poll (cd through
# the link, then reads the four files there) while the switch function every publish, promote
# and roll back uses flips the link between two releases hundreds of times. It must find,
# every time, exactly the whole old set or the whole new set — never no link, never a mix.
t_atomic_switch() {
    fixture
    local S="$R/server/updates" t="$T2" n a b
    for n in 1 2; do
        mkdir -p "$S/releases/$t/0.0.$n-00000000000$n"
        for f in manifest.json manifest.json.sig manifest.json.sig2; do printf '%s of release %s\n' "$f" "$n" >"$S/releases/$t/0.0.$n-00000000000$n/$f"; done
        head -c 30000 /dev/urandom >"$S/releases/$t/0.0.$n-00000000000$n/prro.pkg"
    done
    a="$(cd "$S/releases/$t/0.0.1-000000000001" && sha256sum manifest.json manifest.json.sig manifest.json.sig2 prro.pkg)"
    b="$(cd "$S/releases/$t/0.0.2-000000000002" && sha256sum manifest.json manifest.json.sig manifest.json.sig2 prro.pkg)"
    cat >"$R/switcher.sh" <<'EOS'
set -euo pipefail
. "$1/lib.sh"
SERVER=local
SERVER_DIR="$2"
switch_link rehearsal "$3" "../../releases/$3/0.0.1-000000000001"
[ "$5" = go ] || exit 0
while [ ! -e "$4/reader-started" ]; do sleep 0.01; done
for i in $(seq 1 "${6:-300}"); do
    switch_link rehearsal "$3" "../../releases/$3/0.0.2-000000000002"
    switch_link rehearsal "$3" "../../releases/$3/0.0.1-000000000001"
done
EOS
    cat >"$R/reader.sh" <<'EOS'
link="$1/channels/rehearsal/$2"
seen_a=0 seen_b=0 mixed=0 gone=0
touch "$3/reader-started"
while [ ! -e "$3/stop" ]; do
    if cd "$link" 2>/dev/null; then
        h="$(sha256sum manifest.json manifest.json.sig manifest.json.sig2 prro.pkg 2>&1)"
        cd /
        if [ "$h" = "$4" ]; then seen_a=$((seen_a + 1))
        elif [ "$h" = "$5" ]; then seen_b=$((seen_b + 1))
        else mixed=$((mixed + 1)); fi
    else
        gone=$((gone + 1))
    fi
done
echo "$seen_a $seen_b $mixed $gone" >"$3/reader-counts"
EOS
    local lib="$R/repo/scripts/release"
    bash "$R/switcher.sh" "$lib" "$S" "$t" "$R" once
    bash "$R/reader.sh" "$S" "$t" "$R" "$a" "$b" &
    local reader=$!
    bash "$R/switcher.sh" "$lib" "$S" "$t" "$R" go "${TEETH_SWITCHES:-300}" || true
    touch "$R/stop"
    wait "$reader" || true
    local counts
    counts="$(cat "$R/reader-counts" 2>/dev/null || echo "? ? ? ?")"
    OUT="reader: whole old, whole new, mixed, no link = $counts"
    RC=0
    read -r sa sb mx gn <<<"$counts"
    check "the link switch is one rename: a reader polling through the channel during the switches never finds no link or a mix" \
        bash -c '[ "$1" = 0 ] && [ "$2" = 0 ]' _ "$mx" "$gn"
    [ "$CANARY" = 1 ] || echo "      (reader polls: whole old, whole new, mixed, no link = $counts)"
    check "...and it saw both releases (the poll was not vacuous)" bash -c '[ "$1" -gt 0 ] && [ "$2" -gt 0 ]' _ "$sa" "$sb"
}

# ── cases: promote, status ─────────────────────────────────────────────────────────────────

t_promote() {
    fixture
    ready 0.2.2 && publish_ok 0.2.2 rehearsal || return 0
    local before
    before="$(tree_hash "$R/server/updates/releases")"
    rs promote rehearsal canary
    check "promote -> done (0)" ok_with "channel canary now gives $(rname 0.2.2 "$T1")"
    check "...the next channel points at the SAME release folder, for every target" bash -c '
        [ -n "$1" ] && [ "$1" = "$2" ] && [ -n "$3" ] && [ "$3" = "$4" ]' _ \
        "$(link_of rehearsal "$T1")" "$(link_of canary "$T1")" "$(link_of rehearsal "$T2")" "$(link_of canary "$T2")"
    check "...nothing uploaded, nothing written inside releases/" bash -c '
        ! printf "%s" "$1" | grep -q "cat > " && [ "$2" = "$3" ]' _ "$(last_ssh)" "$before" "$(tree_hash "$R/server/updates/releases")"
    rs promote rehearsal canary
    check "promote again -> already (0)" ok_with "already gives what rehearsal gives"
}

t_promote_empty() {
    fixture
    rs promote rehearsal canary
    check "promote refuses an empty source channel (1)" refused_with "channel rehearsal has no release"
}

t_promote_lower() {
    fixture
    # 0.2.2 is signed AFTER 0.2.3: only the version rule stands between it and the canary channel.
    ready 0.2.3 && ready 0.2.2 && publish_ok 0.2.3 canary && publish_ok 0.2.2 rehearsal || return 0
    rs promote rehearsal canary
    check "promote refuses a version not higher than the next channel's (1)" refused_with "is not higher than 0.2.3"
}

t_status() {
    fixture
    rs status
    check "status with no channel -> 0, says so" ok_with "no channel yet"
    ready 0.2.2 && publish_ok 0.2.2 rehearsal && rs promote rehearsal canary && need_ok "promote" || return 0
    local before
    before="$(tree_hash "$R/server/updates")"
    rs status
    check "status -> 0: per channel and target version, issued_at, SHA-256, 4/4 over https, verify" \
        bash -c '[ "$1" = 0 ] && printf "%s\n" "$2" | grep -qE "canary  $3  0\.2\.2  issued 20[0-9-]+T[0-9:.]+\+00:00  sha256 [0-9a-f]{64}  -> 0\.2\.2-[0-9a-f]{12}  https 4/4  verify: accepted \(2 keys\)"' _ "$RC" "$OUT" "$T1"
    check "...status writes nothing on the server" bash -c '[ "$1" = "$2" ]' _ "$before" "$(tree_hash "$R/server/updates")"
    rm "$R/server/updates/releases/$T2/$(rname 0.2.2 "$T2")/manifest.json.sig2"
    rs status
    check "status of a channel whose release lost its .sig2 -> 1, names the problem" \
        bash -c '[ "$1" = 1 ] && printf "%s\n" "$2" | grep -q "rehearsal  $3  -> .*https 3/4  PROBLEM"' _ "$RC" "$OUT" "$T2"
}

# Last: every output of every run above, for every throwaway key, holds none of its bytes.
t_no_key_printed() {
    local probe="$WORK/leak-probe"
    printf 'x%sx\n' "$(od -An -v -tx1 -j16 -N32 "$WORK/keys/b.key" | tr -d ' \n')" >"$probe"
    check "the key-leak check finds a key's private bytes when they are there (its control)" key_leaks "$probe"
    base64 "$WORK/keys/c.key" >"$probe.b64"
    check "...and a key file as \`base64\` prints it, wrapped (its control)" key_leaks "$probe.b64"
    check "no output of any run above holds a key file's content (hex of the private bytes, the whole file, its base64)" \
        bash -c '! key_leaks "$1" && [ -s "$1" ]' _ "$ALL_OUT"
}

export -f key_leaks
export WORK

CASES=(t_settings_missing t_settings_in_repo t_settings_unknown_key t_key_in_repo t_key_in_release_folder
    t_test_root_fenced t_no_xtrace t_build_ok t_build_not_on_main t_build_wrong_version t_build_usage
    t_build_fresh_fetch t_build_fails t_build_on_server t_sign_ok t_sign_one_key t_sign_same_key_twice
    t_sign_manifest_mismatch t_sign_package_changed t_sign_issued_not_later t_sign_unbuilt_and_partial
    t_tool_missing t_stage_ok t_stage_before_sign t_stage_existing_folder t_stage_interrupted
    t_stage_remote_hash t_stage_fetch_back t_stage_version_once t_server_down t_local_server
    t_publish_unstaged t_publish_new_channel t_publish_lower t_publish_equal t_publish_earlier_issued
    t_publish_missing_sig2 t_publish_and_roll_back t_atomic_switch t_promote t_promote_empty
    t_promote_lower t_status)

for c in "${CASES[@]}"; do
    # `|| true`: a case's own commands do not stop the run (its checks report).
    case "$c" in *"$ONLY"*) "$c" || true ;; esac
done
[ -n "$ONLY" ] || t_no_key_printed

# ── canaries: each rule, switched off in a copy of the scripts, must turn its check RED ─────

# canary <letter> <case> <the check expected RED> <file> <marker> <replacement line>
#   Every line of <file> (release.sh or lib.sh, in a fresh copy) ending in "# rule:<marker>"
#   becomes <replacement line>; then <case> runs on the copy. The canary holds when the named
#   check went RED; it is vacuous (and fails) when no line had the marker.
canary() {
    local letter="$1" case_fn="$2" want="$3" file="$4" marker="$5" repl="$6" copy n=0 line hit
    case "canary-$letter $case_fn" in *"$ONLY"*) ;; *) return 0 ;; esac
    copy="$(mktemp -d "$WORK/canary.XXXXXX")"
    cp "$REAL_DIR/release.sh" "$REAL_DIR/lib.sh" "$REAL_DIR/build-on-server.sh" "$copy/"
    while IFS= read -r line || [ -n "$line" ]; do
        case "$line" in
        *"# rule:$marker") printf '%s\n' "$repl" && n=$((n + 1)) ;;
        *) printf '%s\n' "$line" ;;
        esac
    done <"$copy/$file" >"$copy/$file.new"
    mv "$copy/$file.new" "$copy/$file"
    if [ "$n" = 0 ]; then
        echo "❌ canary $letter: no line of $file ends in '# rule:$marker' — the canary changed nothing"
        FAILED=$((FAILED + 1))
        return 0
    fi
    SRC="$copy"
    CANARY=1
    RED_CHECKS=()
    RED_OUT=""
    "$case_fn" || true
    CANARY=0
    SRC="$REAL_DIR"
    hit=0
    for line in "${RED_CHECKS[@]}"; do [ "$line" = "$want" ] && hit=1; done
    if [ "$hit" = 1 ]; then
        echo "✅ canary $letter ($marker off): RED — \"$want\""
        echo "      it printed: ${RED_OUT:-?}"
        PASS=$((PASS + 1))
    else
        echo "❌ canary $letter ($marker off): \"$want\" stayed GREEN (RED were: ${RED_CHECKS[*]:-none})"
        FAILED=$((FAILED + 1))
    fi
}

NOOP=':'
canary a t_build_not_on_main "build refuses a commit not on main (a side branch) (1)" release.sh ancestor "$NOOP"
canary b t_build_wrong_version "build refuses a version the commit's Cargo.toml does not say (1)" release.sh cargo-version "$NOOP"
canary c t_sign_one_key "sign refuses when verify says fewer than two keys (B is no key of the root) (1)" lib.sh two-keys "$NOOP"
canary d t_sign_manifest_mismatch "sign refuses a manifest that does not say what release.json recorded (1)" release.sh manifest-matches-build "$NOOP"
canary e t_stage_existing_folder "stage refuses an existing release folder (1)" release.sh create-new "$NOOP"
canary f t_stage_remote_hash "stage refuses when the server's SHA-256 differs (a corrupted upload) (1)" release.sh remote-hash "$NOOP"
canary g t_stage_fetch_back "stage refuses a file fetched back over https that differs (the package) (1)" release.sh fetch-back "$NOOP"
canary h t_publish_unstaged "publish refuses an unstaged release (1)" release.sh staged "$NOOP"
canary i t_publish_lower "publish refuses a lower version (1)" release.sh version-higher "$NOOP"
canary i2 t_publish_equal "publish refuses an equal version (1)" release.sh version-higher "$NOOP"
canary j t_publish_earlier_issued "publish refuses a higher version issued earlier than the channel's current (1)" release.sh issued-later "$NOOP"
canary k t_publish_missing_sig2 "...no link switched, for any target" release.sh staged-files "$NOOP"
canary l t_atomic_switch "the link switch is one rename: a reader polling through the channel during the switches never finds no link or a mix" lib.sh atomic-switch \
    '    remote_run /dev/null "mkdir -p $(q "$chdir") && cd $(q "$chdir") && rm -f $(q "$2") && ln -s $(q "$3") $(q "$2")"'
canary m t_key_in_repo "a key path inside the repository -> refused (1)" release.sh key-outside "$NOOP"
canary n t_build_fresh_fetch "build fetches main first: a commit merged after the clone was made builds (0)" release.sh fresh-main "$NOOP"
canary o t_publish_new_channel "...checked through the channel over https" lib.sh relative-link \
    "    printf '../releases/%s/%s' \"\$1\" \"\$2\""
canary p t_publish_new_channel "publish to a channel that does not exist yet creates it (0)" lib.sh relative-link \
    "    printf '%s/releases/%s/%s' \"\$SERVER_DIR\" \"\$1\" \"\$2\""
canary q t_settings_in_repo "settings file inside the repository -> refused (1)" release.sh settings-outside "$NOOP"
canary r t_publish_and_roll_back "...publish, roll back and status wrote nothing inside releases/" lib.sh atomic-switch \
    '    remote_run /dev/null "mkdir -p $(q "$chdir") && cd $(q "$chdir") && rm -f $(q "$tmp") && ln -s $(q "$3") $(q "$tmp") && mv $(q "$tmp") $(q "$2")"'
canary s t_test_root_fenced "a test trust root with an address that is not example.org -> refused (1)" release.sh test-root-fenced "$NOOP"
canary t t_stage_version_once "stage refuses a version already on the server as another release (1)" release.sh version-once "$NOOP"
canary u t_sign_ok "...no key file's content in what it printed" release.sh manifest-matches-build \
    '        base64 "$KEY_A"; manifest_matches "$SIGN_TMP/manifest.json" "$t" || refuse "mismatch"'
canary v t_promote_lower "promote refuses a version not higher than the next channel's (1)" release.sh version-higher-promote "$NOOP"

echo "── release-sequence teeth: $PASS passed, $FAILED failed ──"
[ "$FAILED" -eq 0 ]
