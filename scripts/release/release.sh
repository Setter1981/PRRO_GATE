#!/usr/bin/env bash
# The release sequence of the gateway's self-update (README.md beside this file is the
# operator's guide; this header is the reference):
#
#   release.sh [--settings <file>] build    <commit, 40 hex> <version>
#   release.sh [--settings <file>] sign     <release folder> [--urgency normal|urgent] [--notes <text>]
#   release.sh [--settings <file>] stage    <release folder>
#   release.sh [--settings <file>] publish  <release folder> <channel>
#   release.sh [--settings <file>] promote  <from channel> <to channel>
#   release.sh [--settings <file>] rollback <channel> <target> <version>-<sha12>
#   release.sh [--settings <file>] status
#
# build    the commit must be on freshly fetched main and its rust/prro/Cargo.toml must say the
#          version; every target is built (BUILD_COMMAND, by default build-on-server.sh) into a
#          NEW local release folder <LOCAL_DIR>/<version>-<commit 12>/ with release.json.
# sign     BY THE OPERATOR: update_sign sign (key A), countersign (key B), verify against the
#          production trust root (two distinct keys), and the manifest must say what build
#          recorded. Keys are passed to update_sign by path; this script never reads one.
# stage    uploads into releases/<target>/<version>-<sha12>/ on the server (create-new), compares
#          the server's SHA-256 of every file, fetches the four files back over the outside
#          address and verifies what came back. No channel points at a staged release.
# publish  staged and verified, a higher version, a later issued_at: the channel's link is
#          switched by ONE rename, then the channel is fetched over the outside address and
#          compared byte for byte. Prints the roll-back command.
# promote  the next channel's link to the SAME release folder (nothing built, signed or uploaded).
# rollback a channel's link back to an earlier release folder (gateways never downgrade: this
#          only stops further installs).
# status   reads only: per channel and target what answers over the outside address.
#
# Settings: --settings <file>, else $PRRO_RELEASE_SETTINGS, else
# $HOME/.config/prro-release/settings. Never a file inside this repository (settings.example is
# the template). Every step is safe to run again: one already done says so and changes nothing.
# Exit: 0 done (or already done), 1 refused by a rule, 2 usage, 3 environment (a tool missing,
# the server not reachable, the build failed).
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd -P)"
REPO_ROOT="$(cd "$SCRIPT_DIR/../.." && pwd -P)"
# shellcheck source=lib.sh
. "$SCRIPT_DIR/lib.sh"

TMP="$(mktemp -d "${TMPDIR:-/tmp}/prro-release.XXXXXX")"
SIGN_TMP=""
cleanup() {
    rm -rf -- "$TMP"
    if [ -n "$SIGN_TMP" ]; then rm -rf -- "$SIGN_TMP"; fi
}
trap cleanup EXIT

main_usage() {
    usage "release.sh [--settings <file>] build|sign|stage|publish|promote|rollback|status ..." \
        "release.sh --help for the reference"
}

# ── settings: read and checked before anything else ───────────────────────────────────────

load_and_check_settings() {
    local key value d served=""
    [ -f "$SETTINGS_FILE" ] || usage "no settings file at $SETTINGS_FILE" \
        "make one OUTSIDE the repository from scripts/release/settings.example, and give it" \
        "with --settings <file> (or PRRO_RELEASE_SETTINGS=<file>)"
    if inside "$SETTINGS_FILE" "$REPO_ROOT"; then refuse "the settings file $SETTINGS_FILE is inside the repository ($REPO_ROOT)" "settings name our servers, folders and key files: keep the file outside the repository"; fi # rule:settings-outside
    load_settings "$SETTINGS_FILE"

    for key in LOCAL_DIR GIT_REPO UPDATE_SIGN KEY_A KEY_B BUILD_COMMAND; do
        value="${!key}"
        [ -z "$value" ] || [[ $value == /* ]] || usage "setting $key must be an absolute path, not '$value'"
    done
    # Key files: never inside the repository, the release folders or a served folder. Nothing
    # here reads, copies, moves or lists them; they are only passed to update_sign by path.
    if [ "$SERVER" = local ]; then served="$SERVER_DIR"; fi
    for key in KEY_A KEY_B; do
        value="${!key}"
        [ -n "$value" ] || continue
        for d in "$REPO_ROOT" "$GIT_REPO" "$LOCAL_DIR" "$served"; do
            [ -n "$d" ] || continue
            if inside "$value" "$d"; then refuse "$key ($value) is inside $d" "a release key is kept outside the repository, the release folders and the updates folder"; fi # rule:key-outside
        done
    done
    if [ -n "$SERVER" ] && [ "$SERVER" != local ]; then
        [[ $SERVER =~ ^[A-Za-z0-9_][A-Za-z0-9_.@-]*$ ]] || usage "SERVER must be an ssh host alias or 'local', not '$SERVER'"
    fi
    if [ -n "$SERVER_DIR" ]; then
        SERVER_DIR="${SERVER_DIR%/}"
        [[ $SERVER_DIR =~ ^/[A-Za-z0-9_./-]+$ ]] && [[ $SERVER_DIR != *..* ]] ||
            usage "SERVER_DIR must be an absolute path of plain characters, not '$SERVER_DIR'"
    fi
    if [ -n "$PUBLIC_URL" ]; then
        PUBLIC_URL="${PUBLIC_URL%/}"
        [[ $PUBLIC_URL =~ ^https://[A-Za-z0-9.-]+(:[0-9]+)?(/[A-Za-z0-9_./-]*)?$ ]] ||
            usage "PUBLIC_URL must be an https:// address (what a gateway asks), not '$PUBLIC_URL'"
    fi
    for value in $TARGETS; do is_target "$value" || usage "TARGETS: '$value' is not a target triple"; done
    for value in $CHANNELS; do is_channel "$value" || usage "CHANNELS: '$value' is not a channel name (a-z, 0-9, -)"; done
    case "$BUILD_PROFILE" in release | debug) ;; *) usage "BUILD_PROFILE must be release or debug" ;; esac
    if [ -n "$BUILD_HOST" ]; then
        [[ $BUILD_HOST =~ ^[A-Za-z0-9_][A-Za-z0-9_.@-]*$ ]] || usage "BUILD_HOST must be an ssh host alias, not '$BUILD_HOST'"
    fi
    if [ -n "$BUILD_DIR" ]; then
        [[ $BUILD_DIR =~ ^(/|~/)[A-Za-z0-9_./-]+$ ]] || usage "BUILD_DIR must be a path (absolute or ~/…) of plain characters"
    fi
    if [ -n "$BUILD_GIT_URL" ]; then
        [[ $BUILD_GIT_URL =~ ^[A-Za-z0-9_.:/@~+-]+$ ]] || usage "BUILD_GIT_URL has characters a remote shell would change"
    fi
    if [ -n "$TEST_TRUST_ROOT" ]; then
        [[ $TEST_TRUST_ROOT =~ ^[0-9a-f]{64}(,[0-9a-f]{64})*$ ]] ||
            usage "TEST_TRUST_ROOT: public keys, 64 hex digits each, separated by commas"
        local host="${PUBLIC_URL#https://}"
        host="${host%%[/:]*}"
        if [ "$host" != example.org ] && [[ $host != *.example.org ]]; then refuse "TEST_TRUST_ROOT (throwaway keys) is set, but PUBLIC_URL ($PUBLIC_URL) is not an example.org address" "a test trust root is for the tests only: a release it accepts must never be staged where a gateway could fetch it"; fi # rule:test-root-fenced
    fi
}

# ── build ──────────────────────────────────────────────────────────────────────────────────

step_build() {
    [ $# = 2 ] || usage "release.sh build <commit, 40 hex> <version>"
    local commit="$1" version="$2"
    [[ $commit =~ ^[0-9a-f]{40}$ ]] || usage "the commit must be the full id, 40 lowercase hex digits, not '$commit'"
    is_version "$version" || usage "the version must be MAJOR.MINOR.PATCH, not '$version'"
    need LOCAL_DIR GIT_REPO TARGETS
    [ -n "$BUILD_COMMAND" ] || need BUILD_HOST BUILD_DIR BUILD_GIT_URL
    git -C "$GIT_REPO" rev-parse --git-dir >/dev/null 2>&1 || envfail "GIT_REPO ($GIT_REPO) is not a git repository"

    local main_ref="refs/remotes/$GIT_REMOTE/$GIT_MAIN" main cargo cv
    say "fetching $GIT_REMOTE $GIT_MAIN into $GIT_REPO"
    git -C "$GIT_REPO" fetch -q "$GIT_REMOTE" "+refs/heads/$GIT_MAIN:$main_ref" || envfail "git fetch of $GIT_REMOTE $GIT_MAIN failed" # rule:fresh-main
    main="$(git -C "$GIT_REPO" rev-parse --verify -q "$main_ref^{commit}")" || envfail "no $main_ref in $GIT_REPO"
    git -C "$GIT_REPO" cat-file -e "$commit^{commit}" 2>/dev/null ||
        refuse "commit $commit is not in $GIT_REPO, even after fetching $GIT_REMOTE $GIT_MAIN" \
            "only a commit of $GIT_REMOTE/$GIT_MAIN is released"
    git -C "$GIT_REPO" merge-base --is-ancestor "$commit" "$main" || refuse "commit $commit is not on $GIT_REMOTE/$GIT_MAIN (now ${main:0:12})" "only a commit of main is released: merge the change, then build the merged commit" # rule:ancestor
    cargo="$(git -C "$GIT_REPO" show "$commit:rust/prro/Cargo.toml" 2>/dev/null)" ||
        refuse "there is no rust/prro/Cargo.toml at $commit"
    cv="$(printf '%s\n' "$cargo" | awk -F'"' '/^version *=/ { print $2; exit }')"
    [ "$cv" = "$version" ] || refuse "rust/prro/Cargo.toml at ${commit:0:12} says version '$cv', not $version" "build the version the commit says, or merge the version change first" # rule:cargo-version
    say "commit $commit is on $GIT_REMOTE/$GIT_MAIN (now ${main:0:12}); rust/prro/Cargo.toml there says $version"

    local name="$version-${commit:0:12}" rel part t size sha rc first
    rel="$LOCAL_DIR/$name"
    part="$LOCAL_DIR/.$name.partial"
    if [ -e "$rel" ]; then
        read_release "$rel"
        [ "$REL_COMMIT" = "$commit" ] && [ "$REL_VERSION" = "$version" ] ||
            refuse "$rel is there, but its release.json is not of $commit $version" "look at it by hand"
        for t in $REL_TARGETS; do
            [ -f "$rel/$t/$PKG_NAME" ] && [ "$(sha256sum <"$rel/$t/$PKG_NAME" | cut -d' ' -f1)" = "${REL_SHA[$t]}" ] ||
                refuse "$rel/$t/$PKG_NAME is not what build recorded in release.json" \
                    "the folder changed after build: move it away and build again"
        done
        say "already built: $rel ($REL_TARGETS) — nothing changed"
        say "next (by the operator, with the release keys): release.sh sign $rel"
        return 0
    fi
    mkdir -p "$LOCAL_DIR"
    if [ -e "$part" ]; then
        say "an unfinished build of $name is at $part: it is built again from the start"
        rm -rf -- "$part"
    fi
    mkdir "$part"
    export RELEASE_BUILD_HOST="$BUILD_HOST" RELEASE_BUILD_DIR="$BUILD_DIR" \
        RELEASE_BUILD_GIT_URL="$BUILD_GIT_URL" RELEASE_BUILD_PROFILE="$BUILD_PROFILE"
    for t in $TARGETS; do
        mkdir "$part/$t"
        say "$t: building ${commit:0:12} ($BUILD_PROFILE)"
        rc=0
        if [ -n "$BUILD_COMMAND" ]; then
            "$BUILD_COMMAND" "$commit" "$t" "$part/$t/$PKG_NAME" || rc=$?
        else
            bash "$SCRIPT_DIR/build-on-server.sh" "$commit" "$t" "$part/$t/$PKG_NAME" || rc=$?
        fi
        [ "$rc" = 0 ] || envfail "the build of $t failed (exit $rc)" \
            "$part is left for a look; the next build starts it again"
        [ -s "$part/$t/$PKG_NAME" ] || envfail "the build of $t left no package at $part/$t/$PKG_NAME"
        size="$(stat -c %s "$part/$t/$PKG_NAME")"
        sha="$(sha256sum <"$part/$t/$PKG_NAME" | cut -d' ' -f1)"
        say "$t: $size bytes, sha256 $sha"
    done
    {
        printf '{\n'
        printf '  "release_schema": 1,\n'
        printf '  "commit": "%s",\n' "$commit"
        printf '  "version": "%s",\n' "$version"
        printf '  "profile": "%s",\n' "$BUILD_PROFILE"
        printf '  "built_at": "%s",\n' "$(date -u +%Y-%m-%dT%H:%M:%SZ)"
        printf '  "packages": [\n'
        first=1
        for t in $TARGETS; do
            [ "$first" = 1 ] || printf ',\n'
            first=0
            printf '    {"target": "%s", "file": "%s/%s", "size": %s, "sha256": "%s"}' "$t" "$t" "$PKG_NAME" \
                "$(stat -c %s "$part/$t/$PKG_NAME")" "$(sha256sum <"$part/$t/$PKG_NAME" | cut -d' ' -f1)"
        done
        printf '\n  ]\n}\n'
    } >"$part/release.json"
    mv -T -- "$part" "$rel"
    say "built: $rel (release.json: commit, version, and per target size and SHA-256)"
    say "next (by the operator, with the release keys): release.sh sign $rel"
}

# ── sign ───────────────────────────────────────────────────────────────────────────────────

# require_signed <target> — the target's four files are in the release folder, verify against the
# expected root with two distinct keys, and the manifest says what build recorded. Sets NEW_ISSUED.
require_signed() {
    local t="$1" td="$REL_DIR/$1" f
    for f in "${FILES4[@]}"; do
        [ -f "$td/$f" ] || refuse "$t: $td/$f is not there: the release is not signed" \
            "run first (the operator): release.sh sign $REL_DIR"
    done
    [ "$(sha256sum <"$td/$PKG_NAME" | cut -d' ' -f1)" = "${REL_SHA[$t]}" ] ||
        refuse "$t: $td/$PKG_NAME is no longer the package build recorded in release.json" \
            "the release folder changed after build: build again"
    say "$t: checking the signed files"
    verify_dir "$td" || refuse "$t: the signed files do not verify: $VERIFY_WHY" \
        "remove them (rm -f $td/manifest.json $td/manifest.json.sig $td/manifest.json.sig2) and sign again"
    manifest_matches "$td/manifest.json" "$t" || refuse "$t: the manifest does not say what build recorded: $MISMATCH" \
        "remove the signed files (rm -f $td/manifest.json $td/manifest.json.sig $td/manifest.json.sig2) and sign again"
    NEW_ISSUED="$M_ISSUED"
}

# later_than_every_channel <target> <issued_at> — refuses unless the new manifest is issued after
# every channel's current release for the target (a gateway refuses one issued before the last
# it took).
later_than_every_channel() {
    local t="$1" new="$2" nk ch chans
    nk="$(time_key "$new")" || refuse "$t: the new manifest's issued_at '$new' is not a UTC time as update_sign writes it"
    remote_channels
    chans="$REPLY"
    for ch in $chans; do
        is_channel "$ch" || continue
        channel_current "$ch" "$t"
        [ -n "$CUR_LINK" ] || continue
        [[ $nk > "$(time_key "$CUR_ISSUED")" ]] || refuse "$t: the new manifest is issued at $new, not later than $CUR_ISSUED of $CUR_NAME, channel $ch's current release" "a gateway refuses a manifest issued before the last one it took: is this PC's clock right?" # rule:issued-later-sign
    done
}

step_sign() {
    [ $# -ge 1 ] || usage "release.sh sign <release folder> [--urgency normal|urgent] [--notes <text>]"
    local dir="$1" urgency=normal notes="" t td present f key
    shift
    while [ $# -gt 0 ]; do
        case "$1" in
        --urgency) [ $# -ge 2 ] || usage "--urgency normal|urgent" && urgency="$2" && shift 2 ;;
        --notes) [ $# -ge 2 ] || usage "--notes <text>" && notes="$2" && shift 2 ;;
        *) usage "release.sh sign <release folder> [--urgency normal|urgent] [--notes <text>]" ;;
        esac
    done
    case "$urgency" in normal | urgent) ;; *) usage "--urgency normal|urgent, not '$urgency'" ;; esac
    need UPDATE_SIGN KEY_A KEY_B SERVER SERVER_DIR
    [ -x "$UPDATE_SIGN" ] || envfail "update_sign is not at $UPDATE_SIGN (or cannot be run)"
    read_release "$dir"
    for key in KEY_A KEY_B; do
        if inside "${!key}" "$REL_DIR"; then refuse "$key (${!key}) is inside the release folder $REL_DIR" "a release key is kept outside the repository, the release folders and the updates folder"; fi # rule:key-outside
        [ -f "${!key}" ] || envfail "$key: there is no file at ${!key}"
    done
    [ "$(real "$KEY_A")" != "$(real "$KEY_B")" ] ||
        refuse "KEY_A and KEY_B are the same file ($KEY_A)" "the second signature is made with another key"

    for t in $REL_TARGETS; do
        td="$REL_DIR/$t"
        present=0
        for f in manifest.json manifest.json.sig manifest.json.sig2; do
            if [ -e "$td/$f" ]; then present=$((present + 1)); fi
        done
        if [ "$present" = 3 ]; then
            require_signed "$t"
            say "$t: already signed (issued $NEW_ISSUED) — nothing changed"
            continue
        fi
        [ "$present" = 0 ] || refuse "$t: an unfinished sign: only some of manifest.json, .sig, .sig2 are in $td" \
            "remove them (rm -f $td/manifest.json $td/manifest.json.sig $td/manifest.json.sig2) and run sign again"
        [ -f "$td/$PKG_NAME" ] || refuse "$t: there is no package at $td/$PKG_NAME" "build again"

        SIGN_TMP="$(mktemp -d "$td/.signing.XXXXXX")"
        say "$t: signing $REL_VERSION ($urgency) with key A"
        tool sign --key "$KEY_A" --package "$td/$PKG_NAME" --version "$REL_VERSION" --urgency "$urgency" \
            --target "$t" --out-dir "$SIGN_TMP" --url "$PKG_NAME" --notes "$notes" 2>&1 | sed 's/^/      | /' ||
            envfail "$t: update_sign sign failed (above); nothing was kept"
        say "$t: the second signature, with key B"
        tool countersign --key "$KEY_B" --manifest "$SIGN_TMP/manifest.json" \
            --append "$SIGN_TMP/manifest.json.sig2" 2>&1 | sed 's/^/      | /' ||
            envfail "$t: update_sign countersign failed (above); nothing was kept"
        say "$t: verifying against the $(expected_root) trust root"
        verify_dir "$SIGN_TMP" || refuse "$t: $VERIFY_WHY; nothing was kept" \
            "KEY_A and KEY_B must be two different keys of the trust root"
        read_manifest "$SIGN_TMP/manifest.json" || refuse "$t: the manifest update_sign wrote cannot be read: $M_WHY; nothing was kept"
        manifest_matches "$SIGN_TMP/manifest.json" "$t" || refuse "$t: the manifest does not say what build recorded in release.json: $MISMATCH; nothing was kept" "was the package changed after build? build again" # rule:manifest-matches-build
        NEW_ISSUED="$M_ISSUED"
        later_than_every_channel "$t" "$NEW_ISSUED"
        for f in manifest.json manifest.json.sig manifest.json.sig2; do
            mv -T -- "$SIGN_TMP/$f" "$td/$f"
        done
        rmdir -- "$SIGN_TMP"
        SIGN_TMP=""
        say "$t: signed — $REL_VERSION, issued $NEW_ISSUED, $VERIFY_KEYS distinct keys of the trust root verify"
    done
    say "next: release.sh stage $REL_DIR"
}

# ── stage ──────────────────────────────────────────────────────────────────────────────────

remote_exists() {
    remote_run /dev/null "test -e $(q "$1") || test -L $(q "$1")"
}

stage_target() {
    local t="$1" td="$REL_DIR/$1" name rdir record local_h back f other
    name="$(release_name "$t")"
    rdir="$SERVER_DIR/releases/$t/$name"
    record="$td/staged.txt"
    local_h="$(hashes_of "$td")"
    if remote_exists "$rdir"; then
        if [ -f "$record" ] && [ "$(sed -n '2,$p' "$record")" = "$local_h" ] &&
            remote_hashes "$rdir" && [ "$REPLY" = "$local_h" ]; then
            say "$t: already staged at releases/$t/$name — nothing changed"
            return 0
        fi
        refuse "$t: releases/$t/$name is already on the server, and it is not this release's finished stage" "an interrupted stage, or another release of the same name. Nothing was changed there: a release folder is never completed in place, overwritten or removed by this script." "look at it; if no channel points at it (release.sh status), remove it by hand: ssh $SERVER rm -r $rdir" "then run again: release.sh stage $REL_DIR" # rule:create-new
    fi
    [ ! -f "$record" ] || refuse "$t: $record says staged, but releases/$t/$name is not on the server" \
        "if it was removed on purpose, remove $record and run stage again"
    remote_capture "if [ -d $(q "$SERVER_DIR/releases/$t") ]; then ls -1 $(q "$SERVER_DIR/releases/$t"); fi" ||
        refuse "$t: cannot list releases/$t on the server"
    other="$(printf '%s\n' "$REPLY" | grep -x "${REL_VERSION//./\\.}-[0-9a-f]\{12\}" | grep -vx "$name" | head -1 || true)"
    [ -z "$other" ] || refuse "$t: version $REL_VERSION is already on the server as another release (releases/$t/$other)" "a version number is released once: give this build a higher version" # rule:version-once

    remote_run /dev/null "mkdir -p $(q "$SERVER_DIR/releases/$t")" ||
        refuse "$t: cannot make releases/$t on the server"
    remote_run /dev/null "mkdir $(q "$rdir")" ||
        refuse "$t: cannot make releases/$t/$name on the server (made meanwhile?)" "run stage again to see"
    say "$t: uploading into releases/$t/$name (the package first)"
    for f in "${FILES4[@]}"; do
        upload "$td/$f" "$rdir/$f" ||
            refuse "$t: the upload of $f failed" "releases/$t/$name is left as it is; remove it by hand (ssh $SERVER rm -r $rdir) and stage again"
    done
    remote_hashes "$rdir" || refuse "$t: cannot read the SHA-256 of the files on the server"
    [ "$REPLY" = "$local_h" ] || refuse "$t: the SHA-256 on the server differs from this PC's" "server: $(printf '%s' "$REPLY" | tr '\n' ';')" "here:   $(printf '%s' "$local_h" | tr '\n' ';')" "releases/$t/$name is left as it is; remove it by hand (ssh $SERVER rm -r $rdir) and stage again" # rule:remote-hash
    say "$t: the server's SHA-256 of all four files equals this PC's"
    back="$TMP/back-$t"
    fetch_four "releases/$t/$name" "$back" || refuse "$t: the staged files do not answer over the outside address: $FETCH_WHY" \
        "releases/$t/$name is left as it is; look at the web server, then remove it by hand and stage again"
    for f in "${FILES4[@]}"; do
        cmp -s "$back/$f" "$td/$f" || refuse "$t: $f fetched back from $PUBLIC_URL/releases/$t/$name/ differs from this PC's" "releases/$t/$name is left as it is; remove it by hand (ssh $SERVER rm -r $rdir) and stage again" # rule:fetch-back
    done
    verify_dir "$back" || refuse "$t: what came back over the outside address does not verify: $VERIFY_WHY"
    {
        printf 'releases/%s/%s\n' "$t" "$name"
        printf '%s\n' "$local_h"
    } >"$record.tmp"
    mv -f -- "$record.tmp" "$record"
    say "$t: staged — $PUBLIC_URL/releases/$t/$name/ answers with all four files, equal byte for byte, verify accepts; no channel points at it"
}

step_stage() {
    [ $# = 1 ] || usage "release.sh stage <release folder>"
    need UPDATE_SIGN SERVER SERVER_DIR PUBLIC_URL
    [ -x "$UPDATE_SIGN" ] || envfail "update_sign is not at $UPDATE_SIGN (or cannot be run)"
    read_release "$1"
    local t
    for t in $REL_TARGETS; do require_signed "$t"; done
    for t in $REL_TARGETS; do stage_target "$t"; done
    say "next — publishing is the operator's word, per release: release.sh publish $REL_DIR <channel>"
}

# ── publish / promote / rollback ───────────────────────────────────────────────────────────

# staged_files_ok <target> <remote folder> <record> — the four files are on the server and are
# what was staged. STAGED_WHY says what is not.
staged_files_ok() {
    local t="$1" rdir="$2" record="$3" f
    STAGED_WHY=""
    for f in "${FILES4[@]}"; do
        remote_run /dev/null "test -f $(q "$rdir/$f")" || {
            STAGED_WHY="${rdir#"$SERVER_DIR"/}/$f is not on the server"
            return 1
        }
    done
    remote_hashes "$rdir" || { STAGED_WHY="cannot read the SHA-256 on the server"; return 1; }
    [ "$REPLY" = "$(sed -n '2,$p' "$record")" ] || { STAGED_WHY="the files on the server are not what was staged"; return 1; }
}

# check_through_channel <channel> <target> <link value> <local folder> — after a switch: the link
# holds the value, and the four files fetched through the channel over the outside address are
# byte for byte the local ones. CHECK_WHY says what is not.
check_through_channel() {
    local ch="$1" t="$2" want_link="$3" want="$4" got="$TMP/through-$1-$2" f
    CHECK_WHY=""
    channel_link "$ch" "$t"
    [ "$REPLY" = "$want_link" ] || { CHECK_WHY="channels/$ch/$t points at '$REPLY', not '$want_link'"; return 1; }
    fetch_four "channels/$ch/$t" "$got" || { CHECK_WHY="$FETCH_WHY"; return 1; }
    for f in "${FILES4[@]}"; do
        cmp -s "$got/$f" "$want/$f" || {
            CHECK_WHY="channels/$ch/$t/$f over $PUBLIC_URL differs from the release's"
            return 1
        }
    done
}

rollback_command() { # rollback_command <channel> <target> <release name>
    printf '%q ' bash "$SCRIPT_DIR/release.sh" --settings "$SETTINGS_FILE" rollback "$1" "$2" "$3"
}

# after_switch <channel> <target> <release name> <previous name> <local folder> — check through
# the channel; print the roll-back command.
after_switch() {
    local ch="$1" t="$2" name="$3" prev="$4" want="$5" undo
    if [ -n "$prev" ]; then
        undo="$(rollback_command "$ch" "$t" "$prev")"
    else
        undo="(none: the channel had no release for $t; to stop installs remove the link by hand: ssh $SERVER rm $SERVER_DIR/channels/$ch/$t)"
    fi
    check_through_channel "$ch" "$t" "$(link_value "$t" "$name")" "$want" ||
        refuse "$t: channel $ch was switched to $name, but the check through the outside address failed: $CHECK_WHY" \
            "gateways fetching now are refused (they check the signatures) — roll back:" "  $undo"
    say "$t: channel $ch now gives $name over $PUBLIC_URL/channels/$ch/$t/ (all four files equal; previous: ${prev:-none})"
    say "$t: to roll back: $undo"
}

declare -A PREV
step_publish() {
    [ $# = 2 ] || usage "release.sh publish <release folder> <channel>"
    local ch="$2" t td name rdir record
    in_list "$ch" "$CHANNELS" || usage "channel '$ch' is not one of the settings' CHANNELS ($CHANNELS)"
    need UPDATE_SIGN SERVER SERVER_DIR PUBLIC_URL
    [ -x "$UPDATE_SIGN" ] || envfail "update_sign is not at $UPDATE_SIGN (or cannot be run)"
    read_release "$1"
    local switch=()
    for t in $REL_TARGETS; do
        td="$REL_DIR/$t"
        name="$(release_name "$t")"
        rdir="$SERVER_DIR/releases/$t/$name"
        record="$td/staged.txt"
        [ -f "$record" ] || refuse "$t: this release is not staged (no $record)" "run first: release.sh stage $REL_DIR" # rule:staged
        require_signed "$t"
        [ "$(sed -n '2,$p' "$record")" = "$(hashes_of "$td")" ] ||
            refuse "$t: the signed files changed after they were staged" "look at $td by hand"
        staged_files_ok "$t" "$rdir" "$record" || refuse "$t: the staged release is not whole on the server: $STAGED_WHY" "nothing was switched. Remove releases/$t/$name by hand (ssh $SERVER rm -r $rdir), remove $record, and stage again" # rule:staged-files
        local new_issued="$NEW_ISSUED"
        channel_current "$ch" "$t"
        if [ "$CUR_LINK" = "$(link_value "$t" "$name")" ]; then
            say "$t: channel $ch already gives $name — nothing changed"
            continue
        fi
        if [ -n "$CUR_LINK" ]; then
            [[ "$(version_key "$REL_VERSION")" > "$(version_key "$CUR_VERSION")" ]] || refuse "$t: version $REL_VERSION is not higher than $CUR_VERSION, channel $ch's current release ($CUR_NAME)" "a channel only moves up (a gateway never downgrades): a fix gets a higher version" # rule:version-higher
            [[ "$(time_key "$new_issued")" > "$(time_key "$CUR_ISSUED")" ]] || refuse "$t: this release is issued at $new_issued, not later than $CUR_ISSUED of $CUR_NAME, channel $ch's current release" "a gateway refuses a manifest issued before the last one it took: sign this release again (remove its signed files and staged.txt first; its staged folder by hand)" # rule:issued-later
        fi
        PREV[$t]="$CUR_NAME"
        switch+=("$t")
    done
    if [ ${#switch[@]} = 0 ]; then
        say "channel $ch already gives this release for every target — nothing changed"
        return 0
    fi
    for t in "${switch[@]}"; do
        name="$(release_name "$t")"
        say "$t: switching channel $ch to $name (one rename)"
        switch_link "$ch" "$t" "$(link_value "$t" "$name")" || envfail "$t: the switch of channels/$ch/$t failed on the server"
        after_switch "$ch" "$t" "$name" "${PREV[$t]}" "$REL_DIR/$t"
    done
}

# served_release <target> <release name> <local folder> — the release folder on the server, as
# the outside address serves it: the four files fetched into <local folder>, verified (two keys),
# for the target, its package what the manifest says, and equal to the files on the server's disk.
# Sets M_* of its manifest.
served_release() {
    local t="$1" name="$2" got="$3"
    fetch_four "releases/$t/$name" "$got" || refuse "$t: releases/$t/$name does not answer over the outside address: $FETCH_WHY"
    verify_dir "$got" || refuse "$t: releases/$t/$name does not verify: $VERIFY_WHY"
    read_manifest "$got/manifest.json" || refuse "$t: releases/$t/$name: $M_WHY"
    [ "$M_TARGET" = "$t" ] || refuse "$t: releases/$t/$name is a release for $M_TARGET"
    [ "$name" = "$M_VERSION-${M_SHA:0:12}" ] || refuse "$t: releases/$t/$name holds a manifest of $M_VERSION-${M_SHA:0:12}"
    [ "$(sha256sum <"$got/$PKG_NAME" | cut -d' ' -f1)" = "$M_SHA" ] ||
        refuse "$t: the package of releases/$t/$name is not the one its manifest names"
    remote_hashes "$SERVER_DIR/releases/$t/$name" || refuse "$t: cannot read releases/$t/$name on the server"
    [ "$REPLY" = "$(hashes_of "$got")" ] || refuse "$t: releases/$t/$name on the server differs from what the outside address gives"
}

step_promote() {
    [ $# = 2 ] || usage "release.sh promote <from channel> <to channel>"
    local from="$1" to="$2" t targets name link got src_version src_issued
    in_list "$from" "$CHANNELS" || usage "channel '$from' is not one of the settings' CHANNELS ($CHANNELS)"
    in_list "$to" "$CHANNELS" || usage "channel '$to' is not one of the settings' CHANNELS ($CHANNELS)"
    [ "$from" != "$to" ] || usage "promote from one channel to ANOTHER"
    need UPDATE_SIGN SERVER SERVER_DIR PUBLIC_URL
    [ -x "$UPDATE_SIGN" ] || envfail "update_sign is not at $UPDATE_SIGN (or cannot be run)"
    remote_channel_targets "$from"
    targets=""
    for t in $REPLY; do is_target "$t" && targets="$targets $t"; done
    [ -n "$targets" ] || refuse "channel $from has no release: there is nothing to promote" \
        "publish to it first: release.sh publish <release folder> $from"
    local switch=()
    declare -A NAME_OF
    for t in $targets; do
        channel_current "$from" "$t"
        name="$CUR_NAME"
        link="$CUR_LINK"
        got="$TMP/promote-$t"
        say "$t: channel $from gives $name; checking it as the outside address serves it"
        served_release "$t" "$name" "$got"
        src_version="$M_VERSION"
        src_issued="$M_ISSUED"
        channel_current "$to" "$t"
        if [ "$CUR_LINK" = "$link" ]; then
            say "$t: channel $to already gives $name — nothing changed"
            continue
        fi
        if [ -n "$CUR_LINK" ]; then
            [[ "$(version_key "$src_version")" > "$(version_key "$CUR_VERSION")" ]] || refuse "$t: version $src_version (channel $from) is not higher than $CUR_VERSION, channel $to's current release ($CUR_NAME)" "a channel only moves up" # rule:version-higher-promote
            [[ "$(time_key "$src_issued")" > "$(time_key "$CUR_ISSUED")" ]] || refuse "$t: $name is issued at $src_issued, not later than $CUR_ISSUED of $CUR_NAME, channel $to's current release" "a gateway refuses a manifest issued before the last one it took" # rule:issued-later-promote
        fi
        PREV[$t]="$CUR_NAME"
        NAME_OF[$t]="$name"
        switch+=("$t")
    done
    if [ ${#switch[@]} = 0 ]; then
        say "channel $to already gives what $from gives — nothing changed"
        return 0
    fi
    for t in "${switch[@]}"; do
        say "$t: switching channel $to to ${NAME_OF[$t]}, the release folder channel $from gives (one rename; nothing uploaded)"
        switch_link "$to" "$t" "$(link_value "$t" "${NAME_OF[$t]}")" || envfail "$t: the switch of channels/$to/$t failed on the server"
        after_switch "$to" "$t" "${NAME_OF[$t]}" "${PREV[$t]}" "$TMP/promote-$t"
    done
}

step_rollback() {
    [ $# = 3 ] || usage "release.sh rollback <channel> <target> <version>-<sha12>"
    local ch="$1" t="$2" name="$3" got cur_name cur_version
    in_list "$ch" "$CHANNELS" || usage "channel '$ch' is not one of the settings' CHANNELS ($CHANNELS)"
    is_target "$t" || usage "'$t' is not a target triple"
    is_release_name "$name" || usage "'$name' is not a release folder name (<version>-<sha256, 12 hex>)"
    need UPDATE_SIGN SERVER SERVER_DIR PUBLIC_URL
    [ -x "$UPDATE_SIGN" ] || envfail "update_sign is not at $UPDATE_SIGN (or cannot be run)"
    channel_current "$ch" "$t"
    [ -n "$CUR_LINK" ] || refuse "channel $ch has no release for $t: there is nothing to roll back"
    if [ "$CUR_NAME" = "$name" ]; then
        say "$t: channel $ch already gives $name — nothing changed"
        return 0
    fi
    cur_name="$CUR_NAME"
    cur_version="$CUR_VERSION"
    got="$TMP/rollback-$t"
    say "$t: checking releases/$t/$name as the outside address serves it"
    served_release "$t" "$name" "$got"
    [[ "$(version_key "$M_VERSION")" < "$(version_key "$cur_version")" ]] ||
        refuse "$t: $name ($M_VERSION) is not lower than $cur_version, channel $ch's current release: that is no roll back" \
            "to move a channel up: release.sh publish / promote"
    say "$t: switching channel $ch back to $name (one rename)"
    switch_link "$ch" "$t" "$(link_value "$t" "$name")" || envfail "$t: the switch of channels/$ch/$t failed on the server"
    check_through_channel "$ch" "$t" "$(link_value "$t" "$name")" "$got" ||
        refuse "$t: channel $ch was switched back to $name, but the check through the outside address failed: $CHECK_WHY"
    say "$t: channel $ch gives $name again (was $cur_name)."
    say "$t: a gateway never downgrades: those that took $cur_version keep it; this only stops further installs. The fix is a higher version."
}

# ── status ─────────────────────────────────────────────────────────────────────────────────

step_status() {
    [ $# = 0 ] || usage "release.sh status"
    need UPDATE_SIGN SERVER SERVER_DIR PUBLIC_URL
    [ -x "$UPDATE_SIGN" ] || envfail "update_sign is not at $UPDATE_SIGN (or cannot be run)"
    say "server $SERVER:$SERVER_DIR, outside address $PUBLIC_URL, trust root: $(expected_root)"
    local chans ch t targets name got f answered why n=0 bad=0
    remote_channels
    chans="$REPLY"
    for ch in $chans; do
        is_channel "$ch" || continue
        remote_channel_targets "$ch"
        targets="$REPLY"
        for t in $targets; do
            is_target "$t" || continue
            n=$((n + 1))
            remote_capture "readlink $(q "$SERVER_DIR/channels/$ch/$t")" || REPLY=""
            name="$(release_of_link "$t" "$REPLY")" || name="?($REPLY)"
            got="$TMP/status-$ch-$t"
            mkdir -p "$got"
            answered=0
            why=""
            for f in "${FILES4[@]}"; do
                if fetch_public "channels/$ch/$t/$f" "$got/$f"; then
                    answered=$((answered + 1))
                elif [ -z "$why" ]; then
                    why="$FETCH_WHY"
                fi
            done
            if [ "$answered" = 4 ] && read_manifest "$got/manifest.json"; then
                if [ "$(sha256sum <"$got/$PKG_NAME" | cut -d' ' -f1)" != "$M_SHA" ]; then
                    why="the package is not the one the manifest names"
                elif ! verify_dir "$got" >/dev/null; then
                    why="verify: $VERIFY_WHY"
                elif [ "$M_TARGET" != "$t" ]; then
                    why="the manifest is for $M_TARGET"
                fi
                if [ -z "$why" ]; then
                    say "$ch  $t  $M_VERSION  issued $M_ISSUED  sha256 $M_SHA  -> $name  https 4/4  verify: accepted ($VERIFY_KEYS keys)"
                    continue
                fi
            elif [ "$answered" = 4 ]; then
                why="manifest: $M_WHY"
            fi
            bad=$((bad + 1))
            say "$ch  $t  -> $name  https $answered/4  PROBLEM: $why"
        done
    done
    if [ "$n" = 0 ]; then
        say "no channel yet"
        return 0
    fi
    say "$n channel link(s), $bad with a problem"
    [ "$bad" = 0 ] || exit 1
}

# ── main ───────────────────────────────────────────────────────────────────────────────────

SETTINGS_FILE="${PRRO_RELEASE_SETTINGS:-$HOME/.config/prro-release/settings}"
if [ "${1:-}" = --settings ]; then
    [ $# -ge 2 ] || main_usage
    SETTINGS_FILE="$2"
    shift 2
fi
[ $# -ge 1 ] || main_usage
SETTINGS_FILE="$(real "$SETTINGS_FILE")"
case "$1" in
-h | --help | help)
    sed -n '2,/^set -euo/p' "$SCRIPT_DIR/release.sh" | sed '$d' | sed 's/^# \{0,1\}//'
    exit 0
    ;;
build | sign | stage | publish | promote | rollback | status) STEP="$1" ;;
*) main_usage ;;
esac
shift
load_and_check_settings
"step_$STEP" "$@"
