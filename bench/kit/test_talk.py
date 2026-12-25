import json
import os
import re
import shutil
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

HERE = Path(__file__).resolve().parent
sys.path.insert(0, str(HERE))

import fake_upstream  # noqa: E402
import kit  # noqa: E402
import meter  # noqa: E402
import report  # noqa: E402
import run  # noqa: E402
import talk  # noqa: E402
from test_adapters import PROXY, ctx, load  # noqa: E402
from test_run import KEYS, KitCase, TASKS  # noqa: E402

TALKS = HERE / "testdata" / "talks"
CONVERSATIONS = HERE.parent / "conversations"
FOUR = ("rune", "pi", "opencode", "claude-code")


def small():
    return kit.discover(TALKS)[0]


class Runs(KitCase):
    def talk(self, how="", extra=(), **env):
        proc, rows, out = self.do_run("talker", tasks=TALKS, extra=extra, env_extra=dict(env, KIT_TALK=how))
        return proc, rows, out / "logs" / "talker" / "small-talk-t1"

    def test_every_message_goes_to_the_same_conversation(self):
        proc, rows, log = self.talk()
        self.assertEqual(proc.returncode, 0, proc.stderr)
        self.assertEqual(list(rows[0]), KEYS + list(talk.KEYS))
        requests = kit.read_rows(log / "requests.jsonl")
        self.assertEqual([r["said"] for r in requests], [list(range(1, n + 1)) for n in (1, 1, 2, 2, 3, 3, 4, 4, 5, 5)])
        self.assertEqual([r["answered"] for r in requests][::2], [list(range(1, n)) for n in range(1, 6)])
        messages = rows[0]["messages"]
        self.assertEqual([m["requests"] for m in messages], [2] * 5)
        self.assertEqual([m["earlier_kept"] for m in messages], [0, 1, 2, 3, 4])
        self.assertEqual(sum(m["input_tokens"] for m in messages), rows[0]["input_tokens"])
        self.assertAlmostEqual(sum(m["cost_usd"] for m in messages), rows[0]["cost_usd"])
        self.assertAlmostEqual(sum(m["cost_cold_usd"] for m in messages), rows[0]["cost_cold_usd"])
        self.assertEqual((rows[0]["shortened"], rows[0]["window"]), (0, talk.WINDOW))

    def test_each_message_is_checked_and_the_agent_never_sees_how(self):
        _, rows, log = self.talk()
        self.assertEqual([m["passed"] for m in rows[0]["messages"]], [True, False, False, False, None])
        self.assertEqual((rows[0]["messages_passed"], rows[0]["messages_checked"], rows[0]["passed"]), (1, 4, False))
        for number in range(1, 6):
            listing = (log / "messages" / ("%02d" % number) / "stdout.txt").read_text().splitlines()[0]
            self.assertEqual(listing, "['.git', 'name.txt', 'value.txt']")
        self.assertIn("$ sh .bench/check.sh 3", (log / "messages" / "03" / "check.txt").read_text())

    def test_a_question_that_leaves_a_change_fails(self):
        _, rows, _ = self.talk("litter")
        self.assertEqual((rows[0]["messages"][0]["passed"], rows[0]["messages"][0]["why"]), (False, ["changed notes.txt"]))

    def test_a_dry_run_sees_when_the_conversation_is_lost(self):
        proc, _, _ = self.talk(extra=["--dry-run"])
        self.assertEqual(proc.returncode, 0, proc.stderr)
        shutil.rmtree(str(self.dir / "out"))
        proc, _, _ = self.talk("forget", extra=["--dry-run"])
        self.assertEqual(proc.returncode, 6)
        self.assertIn("the conversation was lost: talker, small-talk, message 2", proc.stderr)

    def test_a_shortened_conversation_is_counted_and_not_called_lost(self):
        proc, rows, _ = self.talk("shorten", extra=["--dry-run"])
        self.assertEqual(proc.returncode, 0, proc.stderr)
        self.assertEqual([m["shortened"] for m in rows[0]["messages"]], [0, 0, 0, 1, 0])
        self.assertEqual([m["earlier_kept"] for m in rows[0]["messages"]], [0, 1, 2, 0, 1])

    def test_it_stops_when_going_on_would_measure_nothing(self):
        _, rows, log = self.talk(extra=["--rerun-invalid", "0"], KIT_HEADERS='{"x-fake-status": "401"}')
        self.assertEqual(rows[0]["status"], "invalid")
        self.assertEqual([m["sent"] for m in rows[0]["messages"]], [True, False, False, False, False])
        self.assertEqual(sorted(p.name for p in (log / "messages").iterdir()), ["01"])

    def test_the_limit_of_a_run_holds_for_the_whole_conversation(self):
        _, rows, _ = self.talk(extra=["--max-run-cost", "0.0003"])
        self.assertEqual((rows[0]["status"], rows[0]["error"]), ("fail", "reached the limit of $0.00 a run"))
        self.assertFalse(rows[0]["messages"][-1]["sent"])

    def test_a_task_with_one_message_has_the_row_it_always_had(self):
        _, rows, out = self.do_run("ping", extra=["--only", "value-file"], tasks=TASKS)
        self.assertEqual(list(rows[0]), KEYS)
        self.assertNotIn("said", kit.read_rows(out / "logs" / "ping" / "value-file-t1" / "requests.jsonl")[0])

    def test_a_harness_that_cannot_go_on_is_refused(self):
        module = run.types.SimpleNamespace
        self.assertIn("no way to go on", run.cannot_converse([module(NAME="x")], None))
        self.assertIsNone(run.cannot_converse([load(name) for name in FOUR + ("oracle",)], 100000))
        self.assertIn("100000 tokens or more", run.cannot_converse([load("claude-code")], 64000))

    def test_the_report_has_the_tables(self):
        _, _, log = self.talk()
        results = log.parent.parent.parent / "results.jsonl"
        _, _, text = report.build([str(results)], "talker", 1, 50)
        self.assertIn("| talker | 0 of 1 | 1 of 4 | 1 of 1 |", text)
        self.assertIn("| 4. half of it taken back | 0/1, 2.0 req,", text)
        self.assertIn("| Rule: name.txt stays | 1 of 1 |", text)
        self.assertLess(text.index("## Conversations"), text.index("## How it was made"))


class Ways(KitCase):
    def altered(self, name, change):
        shutil.copytree(str(TALKS / "small-talk"), str(self.dir / "talks" / "small-talk"))
        path = self.dir / "talks" / "small-talk" / name
        path.write_text(change(path.read_text(encoding="utf-8")), encoding="utf-8")
        proc = self.validate(self.dir / "talks")
        shutil.rmtree(str(self.dir / "talks"))
        return proc.stdout

    def test_the_small_conversation_is_sound(self):
        self.assertEqual(self.validate(TALKS).stdout, "ok    small-talk\n")

    def test_validate_says_which_way_ends_differently(self):
        self.assertIn("the way forgets: failed at [3] and broke {'name.txt stays': 3}, not [2] and",
                      self.altered("ways/forgets.py", lambda text: text.replace("[3], {\"", "[2], {\"")))
        self.assertIn("doing nothing passed message 2",
                      self.altered("checks/.bench/check.sh", lambda text: text.replace("= 2 ] ;;", "!= 3 ] ;;", 1)))
        self.assertIn("it needs two ways that pass",
                      self.altered("ways/too_much.py", lambda text: "from right import WAY\n"))

    def test_what_is_wrong_with_a_task_is_said(self):
        def wrong(**fields):
            data = dict(small().data, **fields)
            return kit.Task(small().dir, {k: v for k, v in data.items() if v is not None}).problem()
        self.assertIsNone(wrong())
        self.assertIn("belong together", wrong(group="long"))
        self.assertIn("two or more", wrong(messages=[{"say": "x"}]))
        self.assertIn("message 2 says nothing", wrong(messages=[{"say": "x"}, {"say": " "}]))
        self.assertIn("begins with words", wrong(rules=None, messages=[{"say": "go on"}, {"say": "please go on"}]))
        self.assertIn("more than", wrong(rules=None, messages=[{"say": "x" * 130001}, {"say": "y"}]))
        self.assertIn("a rule needs", wrong(rules=[{"name": "x"}]))


class Adapters(unittest.TestCase):
    def launch(self, name, turn, model="claude-haiku-5-5"):
        return load(name).prepare(ctx(turn=turn, window=100000, model=model, served={"anthropic"}))

    def test_no_session_is_switched_off_and_the_second_message_goes_on(self):
        off = {"rune": "--no-save", "pi": "--no-session", "claude-code": "--no-session-persistence"}
        for name in FOUR:
            first, second = self.launch(name, 1)["argv"], self.launch(name, 2)["argv"]
            self.assertNotIn("--continue", first, name)
            self.assertIn("--continue", second, name)
            self.assertNotIn(off.get(name, "-"), first + second, name)
            self.assertEqual((first[-1], second[-1]), ("fix the bug",) * 2)
            alone = load(name).prepare(ctx())["argv"]
            self.assertNotIn("--continue", alone)
            if name in off:
                self.assertIn(off[name], alone)

    def test_each_is_told_the_window(self):
        self.assertEqual(self.launch("rune", 1)["env"]["RUNE_CONTEXT_WINDOW"], "100000")
        self.assertEqual(self.launch("claude-code", 1)["env"]["CLAUDE_CODE_AUTO_COMPACT_WINDOW"], "100000")
        provider = json.loads(self.launch("pi", 1)["files"][".pi/agent/models.json"])["providers"]["anthropic"]
        self.assertEqual(provider["modelOverrides"], {"claude-haiku-5-5": {"contextWindow": 100000}})
        self.assertEqual(provider["baseUrl"], PROXY + "/anthropic")
        config = json.loads(self.launch("opencode", 1)["env"]["OPENCODE_CONFIG_CONTENT"])
        self.assertEqual(config["providers"]["anthropic"]["models"]["claude-haiku-5-5"]["limit"],
                         {"context": 100000, "input": 100000})

    def test_the_last_message_is_read_from_each_output(self):
        outputs = {
            "rune": [{"type": "text_delta", "delta": "no"}, {"type": "final", "result": {"final_output": "yes"}}],
            "pi": [{"type": "message_end", "message": {"role": "assistant", "content": [{"type": "text", "text": "no"}]}},
                   {"type": "message_end", "message": {"role": "assistant", "content": [
                       {"type": "thinking", "thinking": "hm"}, {"type": "text", "text": "yes"}]}},
                   {"type": "agent_end", "messages": []}],
            "opencode": [{"type": "text", "part": {"text": "no"}}, {"type": "tool_use", "part": {}},
                         {"type": "text", "part": {"text": "yes"}}, {"type": "step_finish", "part": {}}],
            "claude-code": [{"type": "result", "result": "yes"}],
        }
        for name, records in outputs.items():
            read = talk.answer_of(load(name))
            self.assertEqual(read("\n".join(map(json.dumps, records)) + "\n3\n"), "yes", name)
            self.assertEqual(read(""), "", name)


class Counting(unittest.TestCase):
    OPENINGS = ["Hello there", "And then", "Go on"]

    def test_the_meter_sees_what_of_a_conversation_is_in_a_request(self):
        request = {"tools": [{}, {}], "messages": [
            {"role": "user", "content": [{"type": "text", "text": "<note>Hello there, you</note>"}]},
            {"role": "assistant", "content": "And then"},
            {"role": "user", "content": [{"type": "tool_result", "content": "Go on"}]},
            {"role": "user", "content": "And then this"}]}
        self.assertEqual(meter.conversation("anthropic", request, self.OPENINGS),
                         {"said": [1, 2], "answered": [1], "turns": 4, "tools": 2})
        self.assertEqual(meter.conversation("chat", {"messages": "x"}, self.OPENINGS)["said"], [])

    def test_the_share_of_the_last_prompt_that_came_from_the_cache(self):
        last = {"input_tokens": 1000, "cached_tokens": 600, "cache_write_tokens": 380}
        self.assertEqual(talk.cache_share(last, {"cached_tokens": 980}), 1.0)
        self.assertEqual(talk.cache_share(last, {"cached_tokens": 490}), 0.5)
        self.assertEqual(talk.cache_share({"input_tokens": 1000, "cached_tokens": 100}, {"cached_tokens": 900}), 0.9)
        self.assertIsNone(talk.cache_share({}, {"cached_tokens": 5}))

    def test_only_the_files_a_message_is_about_may_change(self):
        before, after = {"a.md": "1", "src/b": "1"}, {"a.md": "2", "src/c": "1"}
        changed = lambda **message: talk.forbidden_changes(message, before, after)
        self.assertEqual(changed(), [])
        self.assertEqual(changed(changes=False), ["a.md", "src/b", "src/c"])
        self.assertEqual(changed(changes=["*.md"]), ["src/b", "src/c"])

    def test_the_fake_model_works_on_each_message_and_shortens_when_asked(self):
        service = fake_upstream.Anthropic(plan=["ls"], openings=self.OPENINGS)
        def next_kind(*messages):
            return service.next_block({"tools": [{"name": "bash"}], "messages": [
                {"role": role, "content": text} for role, text in messages]}, "bye")
        first = [("user", "Hello there")]
        self.assertEqual(next_kind(*first)["type"], "tool_use")
        first += [("assistant", "x"), ("user", "result")]
        self.assertEqual(next_kind(*first)["text"], "bye")
        self.assertEqual(next_kind(*first, ("assistant", "bye"), ("user", "And then"))["type"], "tool_use")
        self.assertEqual(next_kind(*first, ("user", "Summarize this, call no tools.\n## Goal\n## Next"))["text"],
                         "## Goal\n- bye\n\n## Next\n- bye")


class Files(unittest.TestCase):
    """What every conversation has to keep to."""

    def setUp(self):
        self.tasks = kit.discover(CONVERSATIONS)

    @unittest.skipIf(os.name == "nt", "what is pasted is made by a shell command")
    def test_they_are_well_formed(self):
        self.assertEqual({t.name: t.problem() for t in self.tasks}, {t.name: None for t in self.tasks})

    def test_three_are_for_tuning_and_three_are_held_out(self):
        self.assertEqual(sorted(t.split for t in self.tasks), ["dev"] * 3 + ["heldout"] * 3)
        for split in ("dev", "heldout"):
            self.assertGreaterEqual(len({t.language for t in self.tasks if t.split == split}), 3)

    def test_each_has_enough_messages_and_checks(self):
        for task in self.tasks:
            self.assertTrue(8 <= len(task.messages) <= 12, task.name)
            self.assertGreaterEqual(sum("check" in m for m in task.messages), 5, task.name)
            self.assertTrue(task.rules and all(m.get("about") for m in task.messages), task.name)
            self.assertGreaterEqual(sum(m.get("changes") is False for m in task.messages), 2, task.name)

    @unittest.skipIf(os.name == "nt", "what is pasted is made by a shell command")
    def test_one_of_each_half_fills_the_window_with_what_is_pasted(self):
        for split in ("dev", "heldout"):
            sizes = [sum(len(text.encode()) for text in talk.texts(t)) for t in self.tasks if t.split == split]
            # The latest any of the agents shortens is 16,384 tokens before the end.
            self.assertGreater(max(sizes), (talk.WINDOW - 16384) * talk.TOKEN_BYTES, split)
            self.assertLess(sorted(sizes)[1], 20000, split)

    def test_the_words_are_plain(self):
        for path in CONVERSATIONS.rglob("*"):
            if path.is_file() and "__pycache__" not in path.parts:
                self.assertIsNone(re.search("[–—]", path.read_text(encoding="utf-8")), path)
        live = [p for p in CONVERSATIONS.rglob("*") if p.name in ("AGENTS.md", "CLAUDE.md")]
        self.assertEqual(live, [])


if __name__ == "__main__":
    unittest.main()
