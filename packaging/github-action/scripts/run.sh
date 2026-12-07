#!/usr/bin/env bash
# Runs Rune on one pull request (review) or one issue (issue) and posts the
# outcome with `gh`. action.yml sets the environment; see the README there.
#
# Fails closed: a run that errors, stops at a limit, or leaves no result posts
# a short comment saying so and exits 1.
set -euo pipefail

here=$(cd "$(dirname "$0")" && pwd)
python=${RUNE_ACTION_PYTHON:-python3}
helper() { "$python" "$here/rune_action.py" "$@"; }

mode=${RUNE_ACTION_MODE:-}
case "$mode" in
    review | issue) ;;
    *) echo "mode must be review or issue, not '$mode'" >&2; exit 2 ;;
esac

work=${RUNE_ACTION_WORK:-${RUNNER_TEMP:-/tmp}/rune-action}
mkdir -p "$work"
result="$work/result.json"
rm -f "$result"

# Settings left empty must not reach Rune as empty values.
for name in RUNE_PROVIDER RUNE_MODEL RUNE_BASE_URL; do
    if [ -z "${!name:-}" ]; then
        unset "$name"
    fi
done

if [ -z "${GH_TOKEN:-}" ]; then
    echo "no GitHub token: set the github-token input" >&2
    exit 2
fi

number=${RUNE_ACTION_NUMBER:-}
if [ -z "$number" ]; then
    number=$(helper number --event "${GITHUB_EVENT_PATH:?no event file}")
fi
case "$number" in
    '' | *[!0-9]*) echo "not a pull request or issue number: '$number'" >&2; exit 2 ;;
esac

instructions=${RUNE_ACTION_INSTRUCTIONS:-}
if [ -n "$instructions" ] && [ ! -f "$instructions" ]; then
    echo "instructions file not found: $instructions" >&2
    exit 2
fi
if [ -z "$instructions" ] && [ "$mode" = review ] && [ -f REVIEW.md ]; then
    instructions=REVIEW.md
fi

permission_mode=${RUNE_ACTION_PERMISSION_MODE:-}
if [ -z "$permission_mode" ]; then
    if [ "$mode" = review ]; then permission_mode=ask; else permission_mode=auto; fi
fi
max_cost=${RUNE_ACTION_MAX_COST:-0.50}
timeout=${RUNE_ACTION_TIMEOUT:-900}

comment() {
    # $1: the file holding the comment body.
    if [ "$mode" = review ]; then
        gh pr comment "$number" --body-file "$1"
    else
        gh issue comment "$number" --body-file "$1"
    fi
}

fail_closed() {
    # Posts why the run did not complete and stops the job.
    if helper check --result "$result" --mode "$mode" --comment-out "$work/comment.md"; then
        printf 'Rune could not complete this %s: %s\n' "$mode" "$1" > "$work/comment.md"
    fi
    comment "$work/comment.md" || echo "could not post the failure comment" >&2
    exit 1
}

run_rune() {
    # The model gets no GitHub token: a prompt that talks it into running a
    # command cannot use one. The provider key is read from its own variable.
    local status=0
    if [ -n "${RUNE_ACTION_API_KEY:-}" ]; then
        export RUNE_API_KEY_ENV=RUNE_ACTION_API_KEY
    fi
    # Caches the model catalog so --max-cost knows the model's prices.
    env -u GH_TOKEN -u GITHUB_TOKEN rune models --refresh >/dev/null 2>&1 || true
    env -u GH_TOKEN -u GITHUB_TOKEN \
        rune --permission-mode "$permission_mode" ask --json \
        --max-cost "$max_cost" --timeout "$timeout" \
        < "$work/prompt.md" > "$result" 2> "$work/rune.log" || status=$?
    echo "rune exited with status $status"
    if [ -s "$work/rune.log" ]; then
        echo "::group::rune diagnostics"
        cat "$work/rune.log"
        echo "::endgroup::"
    fi
    helper outputs --result "$result" || true
}

if [ "$mode" = review ]; then
    gh pr view "$number" --json number,title,body,url,headRefOid,baseRefName > "$work/pr.json"
    if ! gh pr diff "$number" > "$work/diff.patch"; then
        # GitHub refuses the diff of a very large pull request.
        echo "Rune could not review this pull request: GitHub did not return its diff." \
            > "$work/comment.md"
        comment "$work/comment.md" || true
        exit 1
    fi
    helper review-prompt --pr "$work/pr.json" --diff "$work/diff.patch" \
        ${instructions:+--instructions "$instructions"} --out "$work/prompt.md"
    run_rune
    if ! helper check --result "$result" --mode review --comment-out "$work/comment.md"; then
        fail_closed "the run did not finish"
    fi
    head=$(helper field --file "$work/pr.json" --key headRefOid)
    repo=${GITHUB_REPOSITORY:?no repository}
    helper review --result "$result" --diff "$work/diff.patch" --commit "$head" \
        --out "$work/review.json"
    if ! gh api --method POST "repos/$repo/pulls/$number/reviews" \
        --input "$work/review.json" > /dev/null; then
        # A line GitHub does not accept fails the whole review; post the
        # findings as one comment instead.
        echo "inline review refused; posting one comment" >&2
        helper review --result "$result" --diff "$work/diff.patch" --no-inline \
            --out "$work/review.json"
        helper field --file "$work/review.json" --key body > "$work/comment.md"
        gh pr comment "$number" --body-file "$work/comment.md"
    fi
    exit 0
fi

# Issue mode: change the code, then commit to a new branch and open a pull
# request against the branch that was checked out.
if [ -n "$(git status --porcelain)" ]; then
    echo "the checkout has changes before the run; start from a clean checkout" >&2
    exit 2
fi
base=${RUNE_ACTION_BASE_BRANCH:-}
if [ -z "$base" ]; then
    base=$(git symbolic-ref --short -q HEAD || true)
fi
if [ -z "$base" ]; then
    base=$(gh repo view --json defaultBranchRef --jq .defaultBranchRef.name)
fi

gh issue view "$number" --json number,title,body,url > "$work/issue.json"
helper issue-prompt --issue "$work/issue.json" \
    ${instructions:+--instructions "$instructions"} --out "$work/prompt.md"
run_rune
if ! helper check --result "$result" --mode issue --comment-out "$work/comment.md"; then
    fail_closed "the run did not finish"
fi

if [ -z "$(git status --porcelain)" ]; then
    {
        echo "Rune finished without changing any file, so no pull request was opened."
        echo
        helper field --file "$result" --key final_output --max-chars 4000
    } > "$work/comment.md"
    comment "$work/comment.md"
    exit 0
fi

helper pr-text --result "$result" --issue "$work/issue.json" \
    --title-out "$work/title.txt" --body-out "$work/body.md"
title=$(cat "$work/title.txt")
branch="rune/issue-$number-${GITHUB_RUN_ID:-local}"
git switch -c "$branch"
git add -A
git -c user.name="${RUNE_ACTION_GIT_NAME:-github-actions[bot]}" \
    -c user.email="${RUNE_ACTION_GIT_EMAIL:-41898282+github-actions[bot]@users.noreply.github.com}" \
    commit -q -m "$title" -m "Refs #$number"

# The token is passed for this push only, so the checkout need not keep it.
server=${GITHUB_SERVER_URL:-https://github.com}
auth=$(printf 'x-access-token:%s' "$GH_TOKEN" | base64 | tr -d '\n')
echo "::add-mask::$auth"
git -c "http.$server/.extraheader=" \
    -c "http.$server/.extraheader=AUTHORIZATION: basic $auth" \
    push -q origin "HEAD:refs/heads/$branch"

url=$(gh pr create --base "$base" --head "$branch" --title "$title" --body-file "$work/body.md")
echo "pr-url=$url" >> "${GITHUB_OUTPUT:-/dev/null}"
printf 'Rune opened %s for this issue.\n\n%s\n' "$url" \
    "$(helper footer --result "$result")" > "$work/comment.md"
comment "$work/comment.md"
