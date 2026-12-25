#!/usr/bin/env bash
# The network and git half of the mutation gate's carry-over (.github/workflows/mutation-diff.yml).
# It only FETCHES: every rule is in carry_over.py. Tested with a stub `gh` and a real git
# fixture in carry_over_teeth.py.
#
#   plan    the round's key (-> $GITHUB_OUTPUT) and the decision (-> $ROUND_DIR/decision.json)
#   record  the round's record (-> $ROUND_DIR/mutation-round.json)
#
# FAIL-CLOSED: whatever cannot be fetched is a full round with the reason named. If this script
# dies or hangs, the step fails without failing the job (`continue-on-error`), no decision is
# left, and `carry_over.py publish` makes the round full.
set -euo pipefail

CO="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)/carry_over.py"
cd "$(git rev-parse --show-toplevel)"
mkdir -p "$ROUND_DIR"

# decision ARGS... — written whole or not at all.
decision() {
  python3 "$CO" decide --legs "$LEGS" --key "$KEY" "$@" > "$ROUND_DIR/decision.tmp"
  mv "$ROUND_DIR/decision.tmp" "$ROUND_DIR/decision.json"
  cat "$ROUND_DIR/decision.json"
}
full() { decision --none "$1"; exit 0; }

case "${1:-}" in
  plan)
    KEY=""
    # CI checks out the pull request MERGED into its base branch: first parent = the base
    # branch's commit, second = the pull request's head. The base's commit is part of the key.
    MERGED_INTO="$(git rev-parse --verify --quiet 'HEAD^1^{commit}')" \
      || full "the checkout has no parent commit"
    MERGED_HEAD="$(git rev-parse --verify --quiet 'HEAD^2^{commit}')" \
      || full "the checkout is not a merge of the pull request into its base branch"
    [ "$MERGED_HEAD" = "$PR_HEAD_SHA" ] \
      || full "the checkout merges $MERGED_HEAD, not the pull request's head $PR_HEAD_SHA"
    for f in diff mutants version; do
      [ -f "$MUTATION_PLAN_DIR/$f" ] || full "run.sh plan left no '$f' to make the round's key from"
    done
    K="$(python3 "$CO" key --root . --legs "$LEGS" --per-shard "$PER_SHARD" \
          --diff "$MUTATION_PLAN_DIR/diff" --mutants "$MUTATION_PLAN_DIR/mutants" \
          --version "$MUTATION_PLAN_DIR/version" --merged-into "$MERGED_INTO")" \
      || full "the round's key could not be made"
    KEY="$K"
    # Written before anything that may fail: a round with a key leaves a record, carried or not.
    echo "key=$KEY" >> "$GITHUB_OUTPUT"

    RUNS="$(gh run list --repo "$GITHUB_REPOSITORY" --workflow mutation-diff.yml --branch "$HEAD_REF" \
          --event pull_request --status completed --json databaseId,headSha --limit 10 \
          --jq '.[] | "\(.databaseId) \(.headSha)"')" \
      || full "the earlier runs could not be listed (gh run list)"
    mapfile -t LINES <<< "$RUNS"
    PREV="" PREV_HEAD=""
    for line in "${LINES[@]}"; do
      read -r id sha <<< "$line"
      [ -n "${id:-}" ] && [ "$id" != "$GITHUB_RUN_ID" ] || continue
      N="$(gh api "repos/$GITHUB_REPOSITORY/actions/runs/$id/artifacts?per_page=100" \
            --jq '[.artifacts[] | select(.name == "mutation-round" and (.expired | not))] | length')" \
        || full "the artifacts of run $id could not be listed"
      if [ "$N" != 0 ]; then PREV="$id" PREV_HEAD="$sha"; break; fi
    done
    [ -n "$PREV" ] || full "no earlier completed run of this branch left a record"
    FROM=(--previous-run "$PREV" --previous-run-head "$PREV_HEAD")
    gh run download "$PREV" --repo "$GITHUB_REPOSITORY" -n mutation-round -D "$ROUND_DIR/previous" \
      || { decision "${FROM[@]}" --none "the record of run $PREV could not be downloaded"; exit 0; }

    : > "$ROUND_DIR/numstat"
    : > "$ROUND_DIR/added"
    # A head that is not in this checkout (a rewritten branch) is not an ancestor either.
    ANCESTOR=no
    if git merge-base --is-ancestor "$PREV_HEAD" "$PR_HEAD_SHA"; then
      ANCESTOR=yes
      # The pull request's OWN head, not HEAD: HEAD is the merge, and a diff to it holds
      # everything the base branch has gained since the branch was made (that is in the key).
      git -c core.quotePath=false diff --numstat --no-renames --no-ext-diff --no-textconv --no-color \
        "$PREV_HEAD" "$PR_HEAD_SHA" > "$ROUND_DIR/numstat"
      git -c core.quotePath=false diff -U0 --no-renames --no-ext-diff --no-textconv --no-color \
        --src-prefix=a/ --dst-prefix=b/ "$PREV_HEAD" "$PR_HEAD_SHA" -- ':(glob)rust/*/tests/**' \
        > "$ROUND_DIR/added"
    fi
    git log -1 --format=%B "$PR_HEAD_SHA" > "$ROUND_DIR/message"
    decision "${FROM[@]}" --previous "$ROUND_DIR/previous/mutation-round.json" --ancestor "$ANCESTOR" \
      --numstat "$ROUND_DIR/numstat" --added "$ROUND_DIR/added" \
      --label "${FULL_LABEL:-}" --message "$ROUND_DIR/message"
    ;;
  record)
    gh api "repos/$GITHUB_REPOSITORY/actions/runs/$GITHUB_RUN_ID/jobs?per_page=100" --paginate \
      --jq '.jobs[] | [.name, .conclusion] | @tsv' > "$ROUND_DIR/jobs"
    python3 "$CO" record --key "$KEY" --head "$PR_HEAD_SHA" --legs "$LEGS" --carry "$CARRY" \
      --jobs "$ROUND_DIR/jobs" > "$ROUND_DIR/mutation-round.tmp"
    mv "$ROUND_DIR/mutation-round.tmp" "$ROUND_DIR/mutation-round.json"
    cat "$ROUND_DIR/mutation-round.json"
    ;;
  *)
    echo "usage: carry_over_ci.sh plan|record" >&2
    exit 2
    ;;
esac
