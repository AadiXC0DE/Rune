"""Tests for the notification hook's choices; nothing is shown or sent."""

from __future__ import annotations

import json
import sys
import unittest
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))

import notify  # noqa: E402


def nothing(_name):
    return None


class Describe(unittest.TestCase):
    def test_each_kind_has_a_title_and_the_workspace_is_named(self):
        title, body = notify.describe(
            {"kind": "approval_needed", "message": "run `git push`?", "cwd": "/home/u/shop"}
        )
        self.assertEqual(title, "rune needs your approval (shop)")
        self.assertEqual(body, "run `git push`?")

    def test_a_long_message_is_shortened_on_one_line(self):
        _, body = notify.describe({"kind": "turn_finished", "message": "word\n" * 200})
        self.assertLessEqual(len(body), notify.MAX_MESSAGE)
        self.assertNotIn("\n", body)
        self.assertTrue(body.endswith("..."))


class Plan(unittest.TestCase):
    def test_ntfy_is_used_only_when_asked_for(self):
        action, (url, data, headers) = notify.plan(
            "rune finished", "done", notify.options(["--ntfy", "topic-1"]), "linux", nothing
        )
        self.assertEqual(action, "http")
        self.assertEqual(url, "https://ntfy.sh/topic-1")
        self.assertEqual(data, b"done")
        self.assertEqual(headers["Title"], "rune finished")

    def test_a_webhook_gets_json(self):
        action, (url, data, headers) = notify.plan(
            "t", "b", notify.options(["--webhook", "https://hooks.example/x"]), "darwin", nothing
        )
        self.assertEqual(action, "http")
        self.assertEqual(json.loads(data), {"text": "t: b"})
        self.assertEqual(headers["Content-Type"], "application/json")

    def test_desktop_commands_per_platform(self):
        action, argv = notify.plan("t", 'say "hi"', {}, "darwin", nothing)
        self.assertEqual((action, argv[0]), ("run", "osascript"))
        self.assertIn('\\"hi\\"', argv[2])
        action, argv = notify.plan("t", "b", {}, "linux", lambda name: "/usr/bin/" + name)
        self.assertEqual(argv, ["/usr/bin/notify-send", "--app-name=rune", "t", "b"])
        action, argv = notify.plan("it's", "b", {}, "win32", lambda name: "C:/ps/" + name)
        self.assertEqual(action, "run")
        self.assertIn("'it''s'", argv[-1])

    def test_a_missing_desktop_tool_is_reported_not_raised(self):
        action, reason = notify.plan("t", "b", {}, "linux", nothing)
        self.assertEqual(action, "none")
        self.assertIn("notify-send", reason)


if __name__ == "__main__":
    unittest.main()
