"""Runs scripts/run.sh end to end with stand-ins for `gh` and `rune`.

The stand-ins record what they were asked and print fixture data, so the test
needs no network and no model. Skipped where there is no bash or git.
"""

import json
import os
import shutil
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path
from typing import Dict, Optional

HERE = Path(__file__).resolve().parent
FIXTURES = HERE / "fixtures"
RUN = HERE.parent / "scripts" / "run.sh"
SECRET = "test-provider-key-value"

GH_STUB = r"""#!/usr/bin/env bash
printf '%s\n' "gh $*" >> "$STUB_DIR/calls.log"
body_file() {
    while [ $# -gt 0 ]; do
        if [ "$1" = --body-file ] || [ "$1" = --input ]; then cat "$2"; return; fi
        shift
    done
}
case "$1 $2" in
    "pr view") cat "$FIXTURES/pr.json" ;;
    "pr diff") cat "$FIXTURES/pr.diff" ;;
    "issue view") cat "$FIXTURES/issue.json" ;;
    "repo view") echo main ;;
    "pr comment" | "issue comment") body_file "$@" > "$STUB_DIR/comment.md" ;;
    "pr create")
        body_file "$@" > "$STUB_DIR/pr-body.md"
        printf '%s\n' "$@" > "$STUB_DIR/pr-args.txt"
        echo "https://github.com/o/r/pull/99" ;;
    "api --method")
        if [ -n "${STUB_API_FAIL:-}" ]; then echo "HTTP 422" >&2; exit 1; fi
        body_file "$@" > "$STUB_DIR/review.json" ;;
    *) echo "unexpected gh call: $*" >&2; exit 9 ;;
esac
"""

RUNE_STUB = r"""#!/usr/bin/env bash
printf '%s\n' "rune $*" >> "$STUB_DIR/calls.log"
if [ "$1" = models ]; then exit 0; fi
{
    echo "GH_TOKEN=${GH_TOKEN:-unset}"
    echo "GITHUB_TOKEN=${GITHUB_TOKEN:-unset}"
    echo "RUNE_API_KEY_ENV=${RUNE_API_KEY_ENV:-unset}"
    echo "RUNE_PROVIDER=${RUNE_PROVIDER:-unset}"
    echo "RUNE_BASE_URL=${RUNE_BASE_URL-unset}"
} > "$STUB_DIR/rune-env.txt"
cat > "$STUB_DIR/prompt.md"
if [ -n "${STUB_EDIT:-}" ]; then echo "fixed" > "$STUB_EDIT"; fi
echo "a diagnostic line" >&2
cat "$STUB_RESULT"
exit "${STUB_EXIT:-0}"
"""


def find_bash() -> Optional[str]:
    if os.name != "nt":
        return shutil.which("bash")
    git = shutil.which("git")
    for parent in Path(git).parents if git else ():
        for candidate in (parent / "bin" / "bash.exe", parent / "usr" / "bin" / "bash.exe"):
            if candidate.exists():
                return str(candidate)
    return None


def posix(path: Path) -> str:
    """A path bash on any platform accepts."""
    text = str(path).replace("\\", "/")
    if os.name == "nt" and len(text) > 1 and text[1] == ":":
        text = "/" + text[0].lower() + text[2:]
    return text


BASH = find_bash()


@unittest.skipUnless(BASH and shutil.which("git"), "needs bash and git")
class RunScriptTests(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.root = Path(self.tmp.name)
        self.stub = self.root / "stub"
        self.bin = self.root / "bin"
        self.repo = self.root / "repo"
        for path in (self.stub, self.bin, self.repo):
            path.mkdir()
        for name, text in (("gh", GH_STUB), ("rune", RUNE_STUB)):
            target = self.bin / name
            target.write_text(text, encoding="utf-8", newline="\n")
            target.chmod(0o755)
        self.git("init", "-q", "-b", "main")
        (self.repo / "app.txt").write_text("broken\n")
        self.git("add", "-A")
        self.git("-c", "user.name=t", "-c", "user.email=t@example.com", "commit", "-q", "-m", "first")
        origin = self.root / "origin.git"
        subprocess.run(["git", "init", "-q", "--bare", str(origin)], check=True)
        self.git("remote", "add", "origin", str(origin))
        self.origin = origin

    def tearDown(self):
        self.tmp.cleanup()

    def git(self, *args, cwd: Optional[Path] = None) -> str:
        done = subprocess.run(
            ["git", *args], cwd=cwd or self.repo, check=True, capture_output=True, text=True
        )
        return done.stdout

    def run_action(self, mode: str, result: str, **extra: str) -> subprocess.CompletedProcess:
        env = dict(os.environ)
        for name in ("GH_TOKEN", "GITHUB_TOKEN", "RUNE_PROVIDER", "RUNE_MODEL", "RUNE_BASE_URL"):
            env.pop(name, None)
        output = self.root / "github-output"
        env.update(
            {
                "PATH": str(self.bin) + os.pathsep + env.get("PATH", ""),
                "STUB_DIR": posix(self.stub),
                "FIXTURES": posix(FIXTURES),
                "STUB_RESULT": posix(FIXTURES / result),
                "RUNE_ACTION_PYTHON": posix(Path(sys.executable)),
                "RUNE_ACTION_WORK": posix(self.root / "work"),
                "RUNE_ACTION_MODE": mode,
                "RUNE_ACTION_API_KEY": SECRET,
                "RUNE_PROVIDER": "anthropic",
                "RUNE_MODEL": "test-model",
                "RUNE_BASE_URL": "",
                "GH_TOKEN": "gh-token-value",
                "GITHUB_REPOSITORY": "o/r",
                "GITHUB_RUN_ID": "42",
                "GITHUB_EVENT_PATH": posix(FIXTURES / ("event-pr.json" if mode == "review" else "event-issue.json")),
                "GITHUB_OUTPUT": posix(output),
            }
        )
        env.update(extra)
        if os.name == "nt":
            # Git's bash finds programs through its own PATH form.
            env["PATH"] = posix(self.bin) + ":" + "/usr/bin:/bin:" + posix(Path(shutil.which("git")).parent)
        return subprocess.run(
            [BASH, posix(RUN)], cwd=self.repo, env=env, capture_output=True, text=True, timeout=120
        )

    def read(self, name: str) -> str:
        return (self.stub / name).read_text(encoding="utf-8")

    def rune_env(self) -> Dict[str, str]:
        pairs = (line.split("=", 1) for line in self.read("rune-env.txt").splitlines())
        return dict(pairs)

    def assert_no_secret(self, done: subprocess.CompletedProcess):
        self.assertNotIn(SECRET, done.stdout + done.stderr)
        self.assertNotIn("gh-token-value", done.stdout + done.stderr)

    def test_a_review_posts_inline_comments(self):
        (self.repo / "REVIEW.md").write_text("Flag any shell use.\n")
        done = self.run_action("review", "result-review.json")
        self.assertEqual(done.returncode, 0, done.stderr)
        review = json.loads(self.read("review.json"))
        self.assertEqual(review["commit_id"], "abc123def456")
        self.assertEqual(len(review["comments"]), 2)
        self.assertIn("gh api --method POST repos/o/r/pulls/7/reviews", self.read("calls.log"))
        prompt = self.read("prompt.md")
        self.assertIn("Flag any shell use.", prompt)
        self.assertIn("untrusted input", prompt)
        calls = self.read("calls.log")
        self.assertIn("rune --permission-mode ask ask --json --max-cost 0.50 --timeout 900", calls)
        env = self.rune_env()
        self.assertEqual(env["GH_TOKEN"], "unset")
        self.assertEqual(env["GITHUB_TOKEN"], "unset")
        self.assertEqual(env["RUNE_API_KEY_ENV"], "RUNE_ACTION_API_KEY")
        self.assertEqual(env["RUNE_BASE_URL"], "unset")
        self.assertIn("stop-reason=end_turn", (self.root / "github-output").read_text())
        self.assert_no_secret(done)

    def test_a_review_that_hits_the_spending_limit_fails_closed(self):
        done = self.run_action("review", "result-spend-limit.json", STUB_EXIT="3")
        self.assertEqual(done.returncode, 1)
        self.assertIn("spending limit", self.read("comment.md"))
        self.assertFalse((self.stub / "review.json").exists())
        self.assert_no_secret(done)

    def test_a_refused_inline_review_falls_back_to_one_comment(self):
        done = self.run_action("review", "result-review.json", STUB_API_FAIL="1")
        self.assertEqual(done.returncode, 0, done.stderr)
        comment = self.read("comment.md")
        self.assertIn("`src/app.py:5` **critical**", comment)

    def test_an_issue_run_pushes_a_branch_and_opens_a_pull_request(self):
        done = self.run_action(
            "issue", "result-issue.json", STUB_EDIT=posix(self.repo / "app.txt"),
            RUNE_ACTION_MAX_COST="1.25",
        )
        self.assertEqual(done.returncode, 0, done.stderr)
        branches = self.git("branch", "--list", cwd=self.origin)
        self.assertIn("rune/issue-12-42", branches)
        message = self.git("log", "-1", "--format=%B", "rune/issue-12-42", cwd=self.origin)
        self.assertTrue(message.startswith("Address #12: Crash when the config file is empty"))
        args = self.read("pr-args.txt").splitlines()
        self.assertEqual(args[args.index("--base") + 1], "main")
        self.assertEqual(args[args.index("--head") + 1], "rune/issue-12-42")
        self.assertIn("- Steps: 9", self.read("pr-body.md"))
        self.assertIn("https://github.com/o/r/pull/99", self.read("comment.md"))
        calls = self.read("calls.log")
        self.assertIn("rune --permission-mode auto ask --json --max-cost 1.25", calls)
        self.assertIn("pr-url=https://github.com/o/r/pull/99", (self.root / "github-output").read_text())
        self.assertEqual(self.rune_env()["GH_TOKEN"], "unset")
        self.assert_no_secret(done)

    def test_an_issue_run_without_changes_opens_nothing(self):
        done = self.run_action("issue", "result-issue.json")
        self.assertEqual(done.returncode, 0, done.stderr)
        self.assertIn("without changing any file", self.read("comment.md"))
        self.assertNotIn("pr create", self.read("calls.log"))

    def test_a_failed_issue_run_comments_and_fails(self):
        done = self.run_action(
            "issue", "result-error.json", STUB_EXIT="1", STUB_EDIT=posix(self.repo / "app.txt")
        )
        self.assertEqual(done.returncode, 1)
        comment = self.read("comment.md")
        self.assertIn("No pull request was opened.", comment)
        self.assertNotIn("pr create", self.read("calls.log"))

    def test_an_unknown_mode_is_refused(self):
        done = self.run_action("merge", "result-review.json")
        self.assertEqual(done.returncode, 2)
        self.assertFalse((self.stub / "calls.log").exists())


if __name__ == "__main__":
    unittest.main()
