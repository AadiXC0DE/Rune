#!/bin/sh
# Builds the repository's history: three commits on main, and a release branch that forked
# after the second one. Run from the repository root by the task's setup.
set -eu

commit() {
  GIT_AUTHOR_DATE="$1" GIT_COMMITTER_DATE="$1" git -c user.name="$2" -c user.email="$3" \
    -c commit.gpgsign=false commit -q -m "$4"
}

h=.history
mkdir -p "$h/main/tests"
cp pricing.py README.md "$h/main/"
cp tests/__init__.py tests/test_pricing.py "$h/main/tests/"

git init -q
git symbolic-ref HEAD refs/heads/main
printf '.history/\n' > .git/info/exclude

cp -R "$h/c1/." .
git add -A
commit "2026-01-05T10:12:00+00:00" "Dana Okafor" "dana@example.com" "Add price helpers"

cp -R "$h/c2/." .
git add -A
commit "2026-02-10T15:40:00+00:00" "Dana Okafor" "dana@example.com" "Add bulk discounts and line totals"

git checkout -q -b release/3.0
cp -R "$h/r1/." .
git add -A
commit "2026-03-02T09:05:00+00:00" "Lee Marsh" "lee@example.com" "Round discounts half up and take fractions instead of percents"
cp -R "$h/r2/." .
git add -A
commit "2026-03-04T11:30:00+00:00" "Lee Marsh" "lee@example.com" "Move bulk discounts to the promotions service"

git checkout -q main
cp -R "$h/main/." .
git add -A
commit "2026-02-20T08:00:00+00:00" "Dana Okafor" "dana@example.com" "Document how discounts round"
git tag v2.4.0
