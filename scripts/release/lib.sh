# shellcheck shell=bash
# scripts/release/lib.sh — the helpers of release.sh. Sourced, never run on its own. teeth.sh
# sources it too: its link-switch test drives `switch_link` directly, the function `publish`,
# `promote` and `rollback` switch with.
#
# Every line that ENFORCES a rule ends in a marker `# rule:<name>`. teeth.sh's canaries replace
# exactly those lines in a copy of this file and of release.sh and show the named check go RED —
# keep a rule's enforcement on its marked line(s), and keep the markers.

# The four files of a release folder, the package first (the order `stage` uploads them in).
FILES4=(prro.pkg manifest.json manifest.json.sig manifest.json.sig2)
PKG_NAME=prro.pkg

STEP="${STEP:-release}"
# What the helpers below set (named here, so that none is ever read unset).
M_SCHEMA="" M_VERSION="" M_TARGET="" M_SIZE="" M_SHA="" M_URL="" M_ISSUED="" M_URGENCY="" M_WHY=""
VERIFY_WHY="" VERIFY_KEYS="" MISMATCH="" FETCH_WHY="" NEW_ISSUED="" REPLY=""
CUR_LINK="" CUR_NAME="" CUR_VERSION="" CUR_ISSUED=""

say() { printf 'release.sh %s: %s\n' "$STEP" "$*"; }

# More lines of the same message, indented.
more() {
    local line
    for line in "$@"; do printf '    %s\n' "$line"; done
}

# refuse <line> [<line>...] — refused by a rule: exit 1. The first line says what, the rest
# what to do.
refuse() {
    printf 'release.sh %s: REFUSED: %s\n' "$STEP" "$1" >&2
    shift
    local line
    for line in "$@"; do printf '    %s\n' "$line" >&2; done
    exit 1
}

# usage <line>... — exit 2.
usage() {
    printf 'release.sh %s: USAGE: %s\n' "$STEP" "$1" >&2
    shift
    local line
    for line in "$@"; do printf '    %s\n' "$line" >&2; done
    exit 2
}

# envfail <line>... — the environment (a tool missing, the server not reachable, the build
# failed): exit 3.
envfail() {
    printf 'release.sh %s: ENVIRONMENT: %s\n' "$STEP" "$1" >&2
    shift
    local line
    for line in "$@"; do printf '    %s\n' "$line" >&2; done
    exit 3
}

# q <value> — the value quoted for a POSIX shell (the server's).
q() {
    local s="${1//\'/\'\\\'\'}"
    printf "'%s'" "$s"
}

# ── settings ──────────────────────────────────────────────────────────────────────────────

SETTING_KEYS=(LOCAL_DIR GIT_REPO GIT_REMOTE GIT_MAIN BUILD_COMMAND BUILD_HOST BUILD_DIR
    BUILD_GIT_URL BUILD_PROFILE TARGETS UPDATE_SIGN KEY_A KEY_B SERVER SERVER_DIR PUBLIC_URL
    CHANNELS TEST_TRUST_ROOT)

# load_settings <file> — KEY=value lines, `#` comments; nothing is expanded or executed.
load_settings() {
    local file="$1" line key value n=0 known
    for key in "${SETTING_KEYS[@]}"; do printf -v "$key" '%s' ""; done
    while IFS= read -r line || [ -n "$line" ]; do
        n=$((n + 1))
        line="${line%$'\r'}"
        line="${line#"${line%%[![:space:]]*}"}"
        case "$line" in '' | '#'*) continue ;; esac
        [[ $line =~ ^([A-Z_][A-Z0-9_]*)[[:space:]]*=(.*)$ ]] ||
            usage "$file:$n: not KEY=value: $line"
        key="${BASH_REMATCH[1]}"
        value="${BASH_REMATCH[2]}"
        value="${value#"${value%%[![:space:]]*}"}"
        value="${value%"${value##*[![:space:]]}"}"
        case "$value" in \"*\") value="${value#\"}" && value="${value%\"}" ;; esac
        known=0
        for k in "${SETTING_KEYS[@]}"; do [ "$k" = "$key" ] && known=1; done
        [ "$known" = 1 ] || usage "$file:$n: unknown setting $key" "known: ${SETTING_KEYS[*]}"
        printf -v "$key" '%s' "$value"
    done <"$file"
    GIT_REMOTE="${GIT_REMOTE:-origin}"
    GIT_MAIN="${GIT_MAIN:-main}"
    BUILD_PROFILE="${BUILD_PROFILE:-release}"
    TARGETS="${TARGETS:-i686-win7-windows-gnu x86_64-pc-windows-gnu}"
    CHANNELS="${CHANNELS:-rehearsal canary stable}"
}

# need <KEY>... — these settings must be set for this step.
need() {
    local key
    for key in "$@"; do
        [ -n "${!key}" ] || usage "setting $key is not set in $SETTINGS_FILE" \
            "see scripts/release/settings.example"
    done
}

# real <path> — the path with every symlink resolved (the path need not exist). Reads no file.
real() {
    realpath -m -- "$1"
}

# inside <path> <folder> — is <path> the folder or inside it (symlinks resolved)?
inside() {
    local p d
    p="$(real "$1")"
    d="$(real "$2")"
    [ "$p" = "$d" ] || [[ $p == "$d"/* ]]
}

# ── names ─────────────────────────────────────────────────────────────────────────────────

is_version() { [[ $1 =~ ^(0|[1-9][0-9]{0,8})\.(0|[1-9][0-9]{0,8})\.(0|[1-9][0-9]{0,8})$ ]]; }
is_target() { [[ $1 =~ ^[A-Za-z0-9_][A-Za-z0-9_.-]*$ ]]; }
is_channel() { [[ $1 =~ ^[a-z][a-z0-9-]*$ ]]; }
is_release_name() { [[ $1 =~ ^(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)-[0-9a-f]{12}$ ]]; }

# in_list <word> <space-separated list>
in_list() {
    local w
    for w in $2; do [ "$w" = "$1" ] && return 0; done
    return 1
}

# version_key <x.y.z> — a string that sorts as the version does (three numbers compared as numbers).
version_key() {
    is_version "$1" || return 1
    local IFS=.
    # shellcheck disable=SC2086
    set -- $1
    printf '%09d%09d%09d' "$1" "$2" "$3"
}

# time_key <issued_at> — a string that sorts as the time does: the RFC 3339 UTC times
# `update_sign sign` writes (`…T…[.fraction](+00:00|Z)`); anything else is not compared (fails).
time_key() {
    [[ $1 =~ ^([0-9]{4})-([0-9]{2})-([0-9]{2})T([0-9]{2}):([0-9]{2}):([0-9]{2})(\.([0-9]{1,9}))?(Z|\+00:00)$ ]] ||
        return 1
    local frac="${BASH_REMATCH[8]}000000000"
    printf '%s%s%s%s%s%s.%s' "${BASH_REMATCH[1]}" "${BASH_REMATCH[2]}" "${BASH_REMATCH[3]}" \
        "${BASH_REMATCH[4]}" "${BASH_REMATCH[5]}" "${BASH_REMATCH[6]}" "${frac:0:9}"
}

# ── JSON, the two shapes this sequence reads ───────────────────────────────────────────────

# mfield <file> <key> — the value of a top-level field of a manifest (the pretty JSON
# `update_sign sign` writes: one field per line, two spaces in) or of release.json; strings
# without their quotes. Fails unless exactly one line holds the field.
mfield() {
    local f="$1" k="$2" n v
    n="$(grep -c "^  \"$k\": " "$f" || true)"
    [ "$n" = 1 ] || return 1
    v="$(sed -n "s/^  \"$k\": \(.*\)$/\1/p" "$f")"
    v="${v%,}"
    case "$v" in \"*\") v="${v#\"}" && v="${v%\"}" ;; esac
    printf '%s' "$v"
}

# read_manifest <file> — sets M_VERSION M_TARGET M_SIZE M_SHA M_URL M_ISSUED M_URGENCY M_SCHEMA;
# fails (with M_WHY) on anything this sequence does not expect.
read_manifest() {
    local f="$1"
    M_WHY=""
    M_SCHEMA="$(mfield "$f" schema_version)" || { M_WHY="no schema_version"; return 1; }
    M_VERSION="$(mfield "$f" version)" || { M_WHY="no version"; return 1; }
    M_TARGET="$(mfield "$f" target)" || { M_WHY="no target"; return 1; }
    M_SIZE="$(mfield "$f" package_size)" || { M_WHY="no package_size"; return 1; }
    M_SHA="$(mfield "$f" package_sha256)" || { M_WHY="no package_sha256"; return 1; }
    M_URL="$(mfield "$f" package_url)" || { M_WHY="no package_url"; return 1; }
    M_ISSUED="$(mfield "$f" issued_at)" || { M_WHY="no issued_at"; return 1; }
    M_URGENCY="$(mfield "$f" urgency)" || { M_WHY="no urgency"; return 1; }
    is_version "$M_VERSION" || { M_WHY="version '$M_VERSION' is not MAJOR.MINOR.PATCH"; return 1; }
    is_target "$M_TARGET" || { M_WHY="target '$M_TARGET'"; return 1; }
    [[ $M_SIZE =~ ^[0-9]+$ ]] || { M_WHY="package_size '$M_SIZE'"; return 1; }
    [[ $M_SHA =~ ^[0-9a-f]{64}$ ]] || { M_WHY="package_sha256 '$M_SHA'"; return 1; }
    time_key "$M_ISSUED" >/dev/null || {
        M_WHY="issued_at '$M_ISSUED' is not a UTC time as update_sign writes it"
        return 1
    }
}

# ── the release folder on this PC ──────────────────────────────────────────────────────────

# read_release <folder> — release.json of a release folder made by `build`: sets REL_DIR
# REL_COMMIT REL_VERSION REL_PROFILE REL_TARGETS (space-separated) and REL_SIZE[t] REL_SHA[t].
# Refuses (exit 1) when it is not one.
declare -A REL_SIZE REL_SHA
read_release() {
    local dir="$1" rj line t
    [ -d "$dir" ] || refuse "$dir is not a folder: a release folder is what build made" \
        "run first: release.sh build <commit> <version>"
    REL_DIR="$(cd "$dir" && pwd -P)"
    rj="$REL_DIR/release.json"
    [ -f "$rj" ] || refuse "$REL_DIR has no release.json: it is not a finished build" \
        "run first: release.sh build <commit> <version>"
    REL_COMMIT="$(mfield "$rj" commit)" || refuse "$rj: no commit"
    REL_VERSION="$(mfield "$rj" version)" || refuse "$rj: no version"
    REL_PROFILE="$(mfield "$rj" profile)" || refuse "$rj: no profile"
    [[ $REL_COMMIT =~ ^[0-9a-f]{40}$ ]] || refuse "$rj: commit '$REL_COMMIT'"
    is_version "$REL_VERSION" || refuse "$rj: version '$REL_VERSION'"
    [ "$(basename "$REL_DIR")" = "$REL_VERSION-${REL_COMMIT:0:12}" ] ||
        refuse "$REL_DIR: the folder's name is not $REL_VERSION-${REL_COMMIT:0:12} (what release.json says)"
    REL_TARGETS=""
    REL_SIZE=()
    REL_SHA=()
    while IFS= read -r line; do
        [[ $line =~ ^\ \ \ \ \{\"target\":\ \"([A-Za-z0-9_.-]+)\",\ \"file\":\ \"([A-Za-z0-9_./-]+)\",\ \"size\":\ ([0-9]+),\ \"sha256\":\ \"([0-9a-f]{64})\"\},?$ ]] ||
            continue
        t="${BASH_REMATCH[1]}"
        [ "${BASH_REMATCH[2]}" = "$t/$PKG_NAME" ] || refuse "$rj: the package of $t is not $t/$PKG_NAME"
        REL_TARGETS="$REL_TARGETS $t"
        REL_SIZE[$t]="${BASH_REMATCH[3]}"
        REL_SHA[$t]="${BASH_REMATCH[4]}"
    done <"$rj"
    REL_TARGETS="${REL_TARGETS# }"
    [ -n "$REL_TARGETS" ] || refuse "$rj names no package"
}

# release_name <target> — the release's folder name on the server: <version>-<sha256, 12 hex>.
release_name() {
    printf '%s-%s' "$REL_VERSION" "${REL_SHA[$1]:0:12}"
}

# hashes_of <folder> — `sha256sum` of the four files, by their names, in the FILES4 order.
hashes_of() {
    (cd "$1" && sha256sum -- "${FILES4[@]}")
}

# ── update_sign ────────────────────────────────────────────────────────────────────────────

# tool <args> — update_sign, against the trust root this run checks with: the compiled-in
# (production) root — PRRO_TEST_RELEASE_ROOT removed from its environment — unless the settings
# name a TEST_TRUST_ROOT (throwaway keys, a test-support build; see load_and_check_settings).
# Key files are only ever passed to it by path.
tool() {
    if [ -n "$TEST_TRUST_ROOT" ]; then
        PRRO_TEST_RELEASE_ROOT="$TEST_TRUST_ROOT" "$UPDATE_SIGN" "$@"
    else
        env -u PRRO_TEST_RELEASE_ROOT "$UPDATE_SIGN" "$@"
    fi
}

expected_root() {
    if [ -n "$TEST_TRUST_ROOT" ]; then echo "REHEARSAL"; else echo "compiled in"; fi
}

# verify_dir <folder> — `update_sign verify` of the manifest and both signature files in the
# folder; its lines are shown. 0 only when the tool accepts — against the expected root — and
# says at least two distinct keys verify. VERIFY_WHY says why not.
verify_dir() {
    local dir="$1" out rc=0 n
    VERIFY_WHY=""
    out="$(tool verify --manifest "$dir/manifest.json" --sig "$dir/manifest.json.sig" \
        --sig2 "$dir/manifest.json.sig2" 2>&1)" || rc=$?
    printf '%s\n' "$out" | sed 's/^/      | /'
    case "$out" in
    *"trust root: $(expected_root)"*) ;;
    *)
        VERIFY_WHY="update_sign did not check against the $(expected_root) trust root"
        return 1
        ;;
    esac
    [ "$rc" = 0 ] || { VERIFY_WHY="update_sign verify refused it (exit $rc)"; return 1; } # rule:two-keys
    n="$(printf '%s\n' "$out" | sed -n 's/^accepted: \([0-9][0-9]*\) distinct keys of the trust root verify.*/\1/p')"
    [ -n "$n" ] && [ "$n" -ge 2 ] || { VERIFY_WHY="update_sign did not say two distinct keys verify"; return 1; } # rule:two-keys
    VERIFY_KEYS="$n"
}

# manifest_matches <manifest> <target> — the manifest says what `build` recorded in
# release.json for that target (version, target, size, SHA-256) and names the package beside it.
# MISMATCH says what differs.
manifest_matches() {
    local m="$1" t="$2"
    MISMATCH=""
    read_manifest "$m" || { MISMATCH="the manifest cannot be read: $M_WHY"; return 1; }
    [ "$M_VERSION" = "$REL_VERSION" ] || { MISMATCH="version $M_VERSION, build recorded $REL_VERSION"; return 1; }
    [ "$M_TARGET" = "$t" ] || { MISMATCH="target $M_TARGET, build recorded $t"; return 1; }
    [ "$M_SIZE" = "${REL_SIZE[$t]}" ] || { MISMATCH="package_size $M_SIZE, build recorded ${REL_SIZE[$t]}"; return 1; }
    [ "$M_SHA" = "${REL_SHA[$t]}" ] || { MISMATCH="package_sha256 $M_SHA, build recorded ${REL_SHA[$t]}"; return 1; }
    [ "$M_URL" = "$PKG_NAME" ] || { MISMATCH="package_url $M_URL, not $PKG_NAME"; return 1; }
    [ "$M_SCHEMA" = 1 ] || { MISMATCH="schema_version $M_SCHEMA"; return 1; }
}

# ── the server: every command there goes through remote_run ────────────────────────────────

# remote_run <stdin file> <command> — run a POSIX sh command "on the server": SERVER=local runs
# it here with sh (a folder on this PC — the tests, a rehearsal); otherwise `ssh <SERVER>`, whose
# remote shell runs the same string. Only plain tools are used there (mkdir, cat, sha256sum, ln,
# mv -T, rm -f of a temporary link, test, ls, readlink). ssh's own failure (255): exit 3.
remote_run() {
    local input="$1" cmd="$2" rc=0
    if [ "$SERVER" = local ]; then
        sh -c "$cmd" <"$input" || rc=$?
    else
        ssh -o BatchMode=yes -o ConnectTimeout=20 -- "$SERVER" "$cmd" <"$input" || rc=$?
        [ "$rc" != 255 ] || envfail "the server '$SERVER' did not answer over ssh (exit 255)" \
            "check: ssh $SERVER true"
    fi
    return "$rc"
}

# remote_capture <command> — remote_run with no input; the output in REPLY.
remote_capture() {
    local rc=0
    remote_run /dev/null "$1" >"$TMP/remote.out" || rc=$?
    REPLY="$(cat "$TMP/remote.out")"
    return "$rc"
}

# upload <local file> <remote path> — create-new: a file that is already there is not overwritten.
upload() {
    remote_run "$1" "set -C && cat > $(q "$2")" # rule:create-new-file
}

# remote_hashes <remote folder> — REPLY = `sha256sum` of its four files, as hashes_of prints them.
remote_hashes() {
    remote_capture "cd $(q "$1") && sha256sum -- ${FILES4[*]}"
}

# channel_link <channel> <target> — REPLY = where channels/<channel>/<target> points ("" when
# there is no link). Refuses a path there that is not a link.
channel_link() {
    local p="$SERVER_DIR/channels/$1/$2"
    remote_capture "if [ -L $(q "$p") ]; then readlink $(q "$p"); elif [ -e $(q "$p") ]; then echo NOT-A-LINK; fi" ||
        refuse "cannot read channels/$1/$2 on the server"
    [ "$REPLY" != NOT-A-LINK ] || refuse "channels/$1/$2 on the server is not a link" \
        "a channel's target is only ever a link; look at it by hand"
}

# link_value <target> <release name> — what a channel's link holds: RELATIVE, two folders up,
# so that it resolves inside the web server's container too (its root is the updates folder).
link_value() {
    printf '../../releases/%s/%s' "$1" "$2" # rule:relative-link
}

# release_of_link <target> <link> — the release name a link value names; fails when the link is
# not one this sequence makes.
release_of_link() {
    local prefix="../../releases/$1/" name
    case "$2" in "$prefix"*) ;; *) return 1 ;; esac
    name="${2#"$prefix"}"
    is_release_name "$name" || return 1
    printf '%s' "$name"
}

# channel_current <channel> <target> — the channel's current release for the target: sets
# CUR_LINK ("" when none), CUR_NAME, CUR_VERSION, CUR_ISSUED (read from the server).
channel_current() {
    local ch="$1" t="$2"
    CUR_NAME="" CUR_VERSION="" CUR_ISSUED=""
    channel_link "$ch" "$t"
    CUR_LINK="$REPLY"
    [ -n "$CUR_LINK" ] || return 0
    CUR_NAME="$(release_of_link "$t" "$CUR_LINK")" ||
        refuse "channels/$ch/$t points at '$CUR_LINK', not at a release folder of this sequence"
    remote_capture "cat $(q "$SERVER_DIR/releases/$t/$CUR_NAME/manifest.json")" ||
        refuse "the current release of channels/$ch/$t ($CUR_NAME) has no readable manifest on the server"
    printf '%s\n' "$REPLY" >"$TMP/current.json"
    read_manifest "$TMP/current.json" ||
        refuse "the current release of channels/$ch/$t ($CUR_NAME): $M_WHY"
    CUR_VERSION="$M_VERSION"
    CUR_ISSUED="$M_ISSUED"
}

# remote_channels — REPLY = the channel folders on the server (one per line; "" when none).
remote_channels() {
    remote_capture "if [ -d $(q "$SERVER_DIR/channels") ]; then ls -1 $(q "$SERVER_DIR/channels"); fi" ||
        refuse "cannot list the channels on the server"
}

# remote_channel_targets <channel> — REPLY = the target links of a channel (no dot names).
remote_channel_targets() {
    remote_capture "if [ -d $(q "$SERVER_DIR/channels/$1") ]; then ls -1 $(q "$SERVER_DIR/channels/$1"); fi" ||
        refuse "cannot list channels/$1 on the server"
}

# switch_link <channel> <target> <link value> — point channels/<channel>/<target> at <link value>
# with ONE rename: a new link under a temporary name in the same folder, then `mv -T` over the
# old one. rename(2) replaces the link whole: a reader resolves the old release or the new, never
# neither, never a mix. The channel's folder is made when it is not there yet. (`-T`: without it
# `mv` would move the new link INTO the folder the old one points at.)
switch_link() {
    local chdir="$SERVER_DIR/channels/$1" tmp=".$2.switching"
    remote_run /dev/null "mkdir -p $(q "$chdir") && cd $(q "$chdir") && rm -f $(q "$tmp") && ln -s $(q "$3") $(q "$tmp") && mv -T $(q "$tmp") $(q "$2")" # rule:atomic-switch
}

# ── the outside address: every fetch goes through fetch_public ─────────────────────────────

# fetch_public <path under PUBLIC_URL> <output file> — over https only, following no redirect
# (what a gateway does). 0: answered 200, the body saved. 1: answered otherwise (FETCH_WHY).
# Not reachable at all: exit 3.
fetch_public() {
    local url="$PUBLIC_URL/$1" code rc=0
    FETCH_WHY=""
    rm -f "$2"
    code="$(curl --fail --silent --show-error --proto =https --max-redirs 0 \
        --connect-timeout 20 --max-time 900 --output "$2" --write-out '%{http_code}' \
        "$url" 2>"$TMP/curl.err")" || rc=$?
    case "$rc" in
    0) ;;
    22)
        FETCH_WHY="$url answered ${code:-an error}"
        return 1
        ;;
    *)
        envfail "$url: curl exit $rc: $(head -c 300 "$TMP/curl.err")" \
            "is the address right and reachable from here?"
        ;;
    esac
    [ "$code" = 200 ] || {
        FETCH_WHY="$url answered $code (only 200 counts; no redirect is followed)"
        return 1
    }
}

# fetch_four <path of a folder under PUBLIC_URL> <local folder> — the four files of a release,
# over the outside address. 1 at the first that does not answer (FETCH_WHY).
fetch_four() {
    local f
    mkdir -p "$2"
    for f in "${FILES4[@]}"; do
        fetch_public "$1/$f" "$2/$f" || return 1
    done
}
