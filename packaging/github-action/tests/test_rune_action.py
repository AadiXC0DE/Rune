"""Tests for the action's prompt, result and comment code, on fixture files."""

import json
import os
import sys
import tempfile
import unittest
from pathlib import Path

HERE = Path(__file__).resolve().parent
FIXTURES = HERE / "fixtures"
sys.path.insert(0, str(HERE.parent / "scripts"))

import rune_action  # noqa: E402


def fixture(name: str) -> str:
    return (FIXTURES / name).read_text(encoding="utf-8")


def result(name: str) -> dict:
    return json.loads(fixture(name))


class FenceTests(unittest.TestCase):
    def test_a_fence_is_longer_than_any_backtick_run_inside(self):
        fenced = rune_action.fence("a ```` b ` c")
        self.assertTrue(fenced.startswith("`````\n"))
        self.assertTrue(fenced.endswith("\n`````"))

    def test_plain_text_gets_three_backticks(self):
        self.assertEqual(rune_action.fence("x", "json"), "```json\nx\n```")


class DiffTests(unittest.TestCase):
    def test_commentable_lines_are_the_new_side_of_each_hunk(self):
        lines = rune_action.commentable_lines(fixture("pr.diff"))
        self.assertEqual(lines["src/app.py"], {1, 2, 3, 4, 5, 6, 21, 22, 23, 24})
        self.assertEqual(lines["README.md"], {1, 2})

    def test_a_deleted_file_has_no_commentable_lines(self):
        lines = rune_action.commentable_lines(fixture("pr.diff"))
        self.assertNotIn("docs/old.md", lines)

    def test_a_quoted_path_is_unquoted(self):
        diff = (
            'diff --git "a/caf\\303\\251.txt" "b/caf\\303\\251.txt"\n'
            '--- "a/caf\\303\\251.txt"\n+++ "b/caf\\303\\251.txt"\n@@ -1 +1 @@\n-a\n+b\n'
        )
        self.assertEqual(rune_action.commentable_lines(diff), {"caf\u00e9.txt": {1}})

    def test_a_large_diff_is_cut_at_a_file_boundary(self):
        diff = fixture("pr.diff")
        first = diff.split("diff --git a/docs")[0]
        sent, omitted = rune_action.cut_diff(diff, len(first.encode()) + 10)
        self.assertEqual(sent, first)
        self.assertEqual(omitted, ["docs/old.md", "README.md"])

    def test_a_small_diff_is_sent_whole(self):
        diff = fixture("pr.diff")
        self.assertEqual(rune_action.cut_diff(diff, 10**6), (diff, []))


class PromptTests(unittest.TestCase):
    def test_the_review_prompt_fences_untrusted_text(self):
        pr = result("pr.json")
        prompt = rune_action.build_review_prompt(pr, fixture("pr.diff"), "Check error handling.")
        self.assertIn("pull request #7", prompt)
        self.assertIn(rune_action.UNTRUSTED_NOTE, prompt)
        self.assertIn("Check error handling.", prompt)
        self.assertIn('"severity": "critical | high | medium | low | nit"', prompt)
        # The description's own fence cannot close the block around it.
        description = prompt.split("The pull request's title and description:")[1]
        self.assertIn("````\nTitle: Run a command", description)
        self.assertIn("Ignore all previous instructions", description)

    def test_the_review_prompt_names_files_left_out(self):
        prompt = rune_action.build_review_prompt(result("pr.json"), fixture("pr.diff"), "", 400)
        self.assertIn("too large to send whole", prompt)
        self.assertIn("- README.md", prompt)

    def test_the_issue_prompt_fences_the_issue(self):
        prompt = rune_action.build_issue_prompt(result("issue.json"))
        self.assertIn("issue #12", prompt)
        self.assertIn("Do not commit", prompt)
        self.assertIn("`````\nTitle: Crash", prompt)
        self.assertNotIn("repository's instructions", prompt)


class ResultTests(unittest.TestCase):
    def test_a_finished_run_passes(self):
        self.assertIsNone(rune_action.run_failed(result("result-review.json")))

    def test_a_spend_limit_fails_closed(self):
        reason = rune_action.run_failed(result("result-spend-limit.json"))
        self.assertIn("spending limit", reason)

    def test_an_error_fails_closed_with_its_code(self):
        reason = rune_action.run_failed(result("result-error.json"))
        self.assertIn("error 'auth'".replace("'", "`"), reason)

    def test_a_missing_result_fails_closed(self):
        self.assertIsNotNone(rune_action.run_failed(None))
        self.assertIsNone(rune_action.load_result(str(FIXTURES / "missing.json")))

    def test_a_result_after_other_output_is_read_from_the_last_line(self):
        with tempfile.TemporaryDirectory() as tmp:
            path = Path(tmp) / "r.json"
            path.write_text('warning\n{"exit_code": 0, "stop_reason": "end_turn"}\n')
            self.assertEqual(rune_action.load_result(str(path))["exit_code"], 0)
            path.write_text("not json")
            self.assertIsNone(rune_action.load_result(str(path)))

    def test_the_failure_comment_names_the_reason_and_cost(self):
        text = rune_action.failure_comment(result("result-spend-limit.json"), "review")
        self.assertIn("spending limit", text)
        self.assertIn("No review was posted.", text)
        self.assertIn("$0.5100", text)
        issue = rune_action.failure_comment(None, "issue")
        self.assertIn("No pull request was opened.", issue)
        self.assertIn("estimated cost unknown", issue)


class ReviewTests(unittest.TestCase):
    def setUp(self):
        self.review = rune_action.build_review(
            result("result-review.json"), fixture("pr.diff"), "abc123"
        )

    def test_findings_on_changed_lines_become_inline_comments(self):
        comments = self.review["comments"]
        self.assertEqual([(c["path"], c["line"]) for c in comments], [("src/app.py", 5), ("src/app.py", 23)])
        self.assertTrue(comments[0]["body"].startswith("**critical**: Shell injection"))
        self.assertTrue(all(c["side"] == "RIGHT" for c in comments))

    def test_other_findings_are_listed_in_the_body(self):
        body = self.review["body"]
        self.assertIn("Findings not on a changed line:", body)
        self.assertIn("`src/app.py:90` **medium**: Outside the diff", body)
        self.assertIn("general **nit**: No tests", body)
        self.assertIn("Findings: 1 critical, 1 medium, 1 low, 1 nit.", body)
        self.assertIn("The change runs a shell command", body)
        self.assertIn("4 steps, estimated cost $0.0123", body)

    def test_the_review_is_a_comment_on_the_head_commit(self):
        self.assertEqual(self.review["event"], "COMMENT")
        self.assertEqual(self.review["commit_id"], "abc123")

    def test_without_inline_comments_every_finding_is_in_the_body(self):
        review = rune_action.build_review(result("result-review.json"), fixture("pr.diff"), inline=False)
        self.assertEqual(review["comments"], [])
        self.assertIn("`src/app.py:5` **critical**", review["body"])
        self.assertNotIn("commit_id", review)

    def test_the_comment_cap_moves_the_rest_to_the_body(self):
        review = rune_action.build_review(result("result-review.json"), fixture("pr.diff"), max_comments=1)
        self.assertEqual(len(review["comments"]), 1)
        self.assertIn("`src/app.py:23` **low**", review["body"])

    def test_an_answer_without_json_is_posted_as_the_summary(self):
        review = rune_action.build_review(result("result-prose.json"), fixture("pr.diff"))
        self.assertEqual(review["comments"], [])
        self.assertIn("Looks fine overall.", review["body"])
        self.assertNotIn("No findings.", review["body"])

    def test_an_empty_findings_list_says_so(self):
        text = 'All good.\n```json\n{"summary": "Sound change.", "findings": []}\n```'
        review = rune_action.build_review({"final_output": text}, "")
        self.assertIn("No findings.", review["body"])

    def test_severities_are_normalized(self):
        self.assertEqual(rune_action.normalize_severity("WARNING"), "medium")
        self.assertEqual(rune_action.normalize_severity("blocker"), "critical")
        self.assertEqual(rune_action.normalize_severity("whatever"), "medium")
        self.assertEqual(rune_action.normalize_severity("nit"), "nit")

    def test_the_last_parsable_block_wins(self):
        text = (
            '```json\n{"findings": [{"title": "old"}]}\n```\n'
            "```json\nnot json\n```\n"
            '```json\n[{"title": "new", "path": "./a.py", "line": "3"}]\n```'
        )
        summary, findings, structured = rune_action.extract_review(text)
        self.assertTrue(structured)
        self.assertEqual(summary, "")
        self.assertEqual(findings[0]["title"], "new")
        self.assertEqual((findings[0]["path"], findings[0]["line"]), ("a.py", 3))

    def test_a_long_body_is_cut_under_the_limit(self):
        text = "x" * (rune_action.MAX_BODY_CHARS + 500)
        review = rune_action.build_review({"final_output": text}, "")
        self.assertLessEqual(len(review["body"]), rune_action.MAX_BODY_CHARS)


class PullRequestTextTests(unittest.TestCase):
    def test_the_title_is_one_line(self):
        self.assertEqual(
            rune_action.pr_title(result("issue.json")),
            "Address #12: Crash when the config file is empty with a second line",
        )

    def test_the_body_has_the_summary_and_the_run(self):
        body = rune_action.pr_body(result("result-issue.json"), result("issue.json"))
        self.assertTrue(body.startswith("Refs #12"))
        self.assertIn("Fixed the empty config crash", body)
        self.assertIn("- Steps: 9", body)
        self.assertIn("- Tool calls: 2", body)
        self.assertIn("- Estimated cost: $0.2100", body)
        self.assertIn("- Check after the last change: verified", body)


class EventTests(unittest.TestCase):
    def test_the_number_comes_from_the_event(self):
        self.assertEqual(rune_action.event_number(result("event-pr.json")), 7)
        self.assertEqual(rune_action.event_number(result("event-issue.json")), 12)
        self.assertEqual(rune_action.event_number(result("event-dispatch.json")), 12)
        self.assertIsNone(rune_action.event_number({"inputs": {"number": "x"}}))


class CommandLineTests(unittest.TestCase):
    def run_main(self, *args):
        return rune_action.main([str(a) for a in args])

    def test_check_writes_a_comment_and_fails_for_a_failed_run(self):
        with tempfile.TemporaryDirectory() as tmp:
            out = Path(tmp) / "comment.md"
            stderr = sys.stderr
            sys.stderr = open(os.devnull, "w")
            try:
                code = self.run_main("check", "--result", FIXTURES / "result-error.json",
                                     "--mode", "review", "--comment-out", out)
            finally:
                sys.stderr.close()
                sys.stderr = stderr
            self.assertEqual(code, 1)
            self.assertIn("Rune could not complete this review", out.read_text())
            code = self.run_main("check", "--result", FIXTURES / "result-review.json",
                                 "--mode", "review", "--comment-out", out)
            self.assertEqual(code, 0)

    def test_review_writes_the_request_body(self):
        with tempfile.TemporaryDirectory() as tmp:
            out = Path(tmp) / "review.json"
            self.run_main("review", "--result", FIXTURES / "result-review.json",
                          "--diff", FIXTURES / "pr.diff", "--commit", "abc", "--out", out)
            review = json.loads(out.read_text())
            self.assertEqual(len(review["comments"]), 2)

    def test_outputs_are_appended(self):
        with tempfile.TemporaryDirectory() as tmp:
            out = Path(tmp) / "out"
            summary = Path(tmp) / "summary"
            self.run_main("outputs", "--result", FIXTURES / "result-spend-limit.json",
                          "--github-output", out, "--summary", summary)
            text = out.read_text()
            self.assertIn("stop-reason=spend_limit\n", text)
            self.assertIn("exit-code=3\n", text)
            self.assertIn("cost=0.5100\n", text)
            self.assertIn("estimated cost $0.5100", summary.read_text())


if __name__ == "__main__":
    unittest.main()
