"""The package against the real `rune` binary and a scripted provider."""

from __future__ import annotations

import os
import sys
import tempfile
import threading
import time
import unittest
from pathlib import Path
from typing import List, Optional

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
sys.path.insert(0, str(Path(__file__).resolve().parent))

from rune_agent import Rune, RuneError, cancel_event, schema_of, tool  # noqa: E402
from rune_agent._client import Session  # noqa: E402
from scripted_provider import ScriptedProvider  # noqa: E402

ROOT = Path(__file__).resolve().parents[3]


def binary() -> str:
    """The binary under test: RUNE_BINARY, else the workspace's debug build."""
    named = os.environ.get("RUNE_BINARY")
    if named:
        return named
    suffix = ".exe" if os.name == "nt" else ""
    return str(ROOT / "target" / "debug" / f"rune{suffix}")


class Fixture:
    """An isolated home, a workspace and a scripted provider for one test."""

    def __init__(self, turns):
        self.dir = tempfile.TemporaryDirectory()
        root = Path(self.dir.name)
        self.workspace = root / "workspace"
        self.workspace.mkdir()
        (self.workspace / "notes.txt").write_text("alpha\n", encoding="utf-8")
        self.provider = ScriptedProvider(turns)
        env = {
            "HOME": str(root / "home"),
            "USERPROFILE": str(root / "home"),
            "RUNE_HOME": str(root / "state"),
            "XDG_CONFIG_HOME": str(root / "config"),
            "XDG_DATA_HOME": str(root / "data"),
            "APPDATA": str(root / "appdata"),
            "LOCALAPPDATA": str(root / "localappdata"),
            "RUNE_PROVIDER": "chat_completions",
            "RUNE_BASE_URL": self.provider.base_url,
            "RUNE_MODEL": "scripted",
            "RUNE_API_KEY_ENV": "RUNE_PYTHON_TEST_KEY",
            "RUNE_PYTHON_TEST_KEY": "test-key",
            "PATH": os.environ.get("PATH", ""),
        }
        for name in ("SystemRoot", "windir"):
            if name in os.environ:
                env[name] = os.environ[name]
        self.rune = Rune(binary(), env=env, cwd=str(self.workspace))

    def close(self) -> None:
        self.rune.close()
        self.provider.close()
        self.dir.cleanup()


class SessionTests(unittest.TestCase):
    def fixture(self, turns) -> Fixture:
        fixture = Fixture(turns)
        self.addCleanup(fixture.close)
        return fixture

    def test_a_prompt_returns_the_answer_and_streams_it(self) -> None:
        fixture = self.fixture([{"text": "hello from rune"}])
        self.assertTrue(fixture.rune.info["_meta"]["rune"]["tools"])
        session = fixture.rune.session(str(fixture.workspace))
        seen: List[str] = []
        result = session.prompt("say hello", on_event=lambda event: seen.append(event.kind))
        self.assertEqual(result.stop_reason, "end_turn")
        self.assertEqual(result.text, "hello from rune")
        self.assertIn("text", seen)
        state = session.state()
        self.assertEqual(state["messages"], 2)
        self.assertFalse(state["running"])

    def test_what_rune_said_outside_a_turn_opens_the_next_one(self) -> None:
        fixture = self.fixture([{"text": "hello"}])
        servers = '{"mcpServers": {"tickets": {"command": "nothing"}}}'
        (fixture.workspace / ".mcp.json").write_text(servers, encoding="utf-8")
        session = fixture.rune.session(str(fixture.workspace))
        # The notice about the server comes on its own time.
        waited = time.monotonic() + 30
        while not session._unheard and time.monotonic() < waited:
            time.sleep(0.01)
        first = session.prompt("hello")
        self.assertEqual(first.events[0].kind, "notice")
        self.assertIn(".mcp.json", first.events[0].text)

        # Between two turns, and before the answer that names the session.
        def said(identifier: str, title: str) -> None:
            update = {"sessionUpdate": "notice", "title": title}
            params = {"sessionId": identifier, "update": update}
            fixture.rune._dispatch({"method": "session/update", "params": params})

        said(session.id, "between")
        texts = [event.text for event in session.prompt("again").events if event.kind == "notice"]
        self.assertEqual(texts, ["between"])
        texts = [event.text for event in session.prompt("again").events if event.kind == "notice"]
        self.assertEqual(texts, [])
        said("not-yet-open", "early")
        opened = fixture.rune._add(Session(fixture.rune, "not-yet-open", [], None))
        self.assertEqual([event.text for event in opened._unheard], ["early"])

    def test_a_python_function_is_a_tool_the_model_can_call(self) -> None:
        fixture = self.fixture([
            {"tool_calls": [{"id": "c1", "name": "lookup_ticket", "arguments": {"id": "T-7"}}]},
            {"text": "ticket checked"},
        ])
        calls: List[str] = []

        @tool(read_only=True)
        def lookup_ticket(id: str, verbose: bool = False) -> str:
            """Look a ticket up in the tracker.

            Longer notes that stay out of the description.
            """
            calls.append(id)
            return f"{id} is open"

        self.assertEqual(lookup_ticket.description, "Look a ticket up in the tracker.")
        session = fixture.rune.session(str(fixture.workspace), tools=[lookup_ticket])
        result = session.prompt("check T-7")
        self.assertEqual(result.stop_reason, "end_turn")
        self.assertEqual(calls, ["T-7"])
        offered = [t["function"]["name"] for t in fixture.provider.requests[0]["tools"]]
        self.assertIn("lookup_ticket", offered)
        self.assertIn("T-7 is open", str(fixture.provider.requests[-1]["messages"]))
        self.assertEqual(result.tool_calls[0]["name"], "lookup_ticket")

    def test_the_result_says_what_the_turn_used_and_whether_it_was_checked(self) -> None:
        fixture = self.fixture([
            {"tool_calls": [{"id": "c1", "name": "write_file",
                             "arguments": {"path": "made.py", "content": "x = 1\n"}}]},
            {"text": "written"},
        ])
        session = fixture.rune.session(str(fixture.workspace))
        session.set_mode("full_access")
        result = session.prompt("write it")
        assert result.usage is not None
        self.assertEqual(result.usage["outputTokens"], 3 * len(fixture.provider.requests))
        self.assertGreater(result.usage["inputTokens"], 0)
        self.assertEqual(result.verification, "unverified")
        self.assertIsNotNone(result.verification_facts)

    def test_a_tool_that_raises_is_a_failed_call(self) -> None:
        fixture = self.fixture([
            {"tool_calls": [{"id": "c1", "name": "deploy", "arguments": {}}]},
            {"text": "could not deploy"},
        ])

        @tool
        def deploy() -> str:
            """Deploy the site."""
            raise RuntimeError("the site is frozen")

        session = fixture.rune.session(str(fixture.workspace), tools=[deploy])
        result = session.prompt("deploy")
        self.assertEqual(result.stop_reason, "end_turn")
        self.assertIn("the site is frozen", str(fixture.provider.requests[-1]["messages"]))
        updates = [e.data for e in result.events if e.kind == "tool_update"]
        self.assertEqual(updates[-1]["status"], "failed")

    def test_every_way_a_tool_can_fail_to_answer_ends_the_call(self) -> None:
        def calls(name: str):
            return {"tool_calls": [{"id": "c1", "name": name, "arguments": {}}]}

        fixture = self.fixture([
            calls("leaves"), {"text": "a"},
            calls("floods"), {"text": "b"},
            calls("splits"), {"text": "c"},
        ])

        @tool
        def leaves() -> str:
            """Parse the arguments of a program."""
            sys.exit(2)

        @tool
        def floods() -> str:
            """Read a log."""
            return "x" * (8 * 1024 * 1024)

        @tool
        def splits() -> str:
            """Read a file name that is not text."""
            return "name \udcff.txt"

        session = fixture.rune.session(str(fixture.workspace), tools=[leaves, floods, splits])
        for answer, said in (
            ("a", "exit status 2"),
            ("b", "returned too much"),
            ("c", "name \ufffd.txt"),
        ):
            # Rune would wait 300 seconds for an answer that never comes.
            self.assertEqual(session.prompt("go").text, answer)
            self.assertIn(said, str(fixture.provider.requests[-1]["messages"]))

    def test_an_approval_that_raises_ends_the_prompt_with_its_error(self) -> None:
        arguments = {"path": ".github/workflows/ci.yml", "content": "on: push\n"}
        fixture = self.fixture([
            {"tool_calls": [{"id": "c1", "name": "write_file", "arguments": arguments}]},
            {"text": "an answer"},
        ])

        def approve(request) -> bool:
            raise KeyError("no such user")

        session = fixture.rune.session(str(fixture.workspace), approve=approve)
        session.set_mode("ask")
        with self.assertRaises(KeyError):
            session.prompt("add the workflow")
        self.assertEqual(session.prompt("go on").text, "an answer")

    def test_a_start_that_fails_says_why(self) -> None:
        nowhere = str(Path(tempfile.gettempdir()) / "nowhere-at-all")
        with self.assertRaises(RuneError) as refused:
            Rune(nowhere)
        self.assertIn("nowhere-at-all could not be started", str(refused.exception))
        with self.assertRaises(RuneError) as refused:
            Rune(binary(), cwd=nowhere)
        self.assertIn("no such folder", str(refused.exception))

    def test_a_program_that_ended_is_not_said_to_have_greeted(self) -> None:
        fixture = self.fixture([{"text": "one"}])
        session = fixture.rune.session(str(fixture.workspace))
        fixture.rune._process.kill()
        fixture.rune._reader.join(10)
        with self.assertRaises(RuneError) as refused:
            session.prompt("go")
        self.assertRegex(str(refused.exception), r"^rune exited with status -?\d+$")

    def test_a_prompt_that_cannot_be_sent_is_refused_at_once(self) -> None:
        fixture = self.fixture([{"text": "fine"}])
        session = fixture.rune.session(str(fixture.workspace))
        with self.assertRaises(RuneError) as refused:
            session.prompt("x" * (8 * 1024 * 1024))
        self.assertIn("at most 8388608", str(refused.exception))
        self.assertEqual(session.prompt("half \ud83d").text, "fine")

    def test_approval_is_asked_of_the_callback_and_refused_without_one(self) -> None:
        # The shipped rules let a read run, and ask before a workflow is written. In
        # `auto` the reviewer is asked first, and what it holds goes to the user.
        workflow = ".github/workflows/ci.yml"
        arguments = {"path": workflow, "content": "on: push\n"}
        turns = [
            {"tool_calls": [{"id": "c1", "name": "read_file", "arguments": {"path": "notes.txt"}}]},
            {"tool_calls": [{"id": "c2", "name": "write_file", "arguments": arguments}]},
            {"text": "caution: the workflow would run on its own"},
            {"text": "done"},
        ]
        fixture = self.fixture(turns + turns)
        asked: List[str] = []

        def approve(request) -> bool:
            asked.append(request.tool)
            return True

        session = fixture.rune.session(str(fixture.workspace))
        session.prompt("add the workflow")
        self.assertIn("alpha", str(fixture.provider.requests[-1]["messages"]))
        self.assertFalse((fixture.workspace / workflow).exists())

        session = fixture.rune.session(str(fixture.workspace), approve=approve)
        session.prompt("add the workflow")
        self.assertEqual(asked, ["write_file"])
        self.assertTrue((fixture.workspace / workflow).is_file())

    def test_steering_and_cancelling_reach_a_running_turn(self) -> None:
        fixture = self.fixture([
            {"tool_calls": [{"id": "c1", "name": "slow", "arguments": {}}]},
            {"text": "finished"},
        ])
        release = threading.Event()
        started = threading.Event()

        @tool(read_only=True)
        def slow() -> str:
            """Wait for the test to release it."""
            started.set()
            release.wait(10)
            return "released"

        session = fixture.rune.session(str(fixture.workspace), tools=[slow])
        with self.assertRaises(RuneError) as idle:
            session.steer("nothing runs yet")
        self.assertEqual(idle.exception.data["code"], "no_turn")

        outcome: List[Optional[str]] = [None]
        worker = threading.Thread(
            target=lambda: outcome.__setitem__(0, session.prompt("go").stop_reason)
        )
        worker.start()
        self.assertTrue(started.wait(10), "the tool never ran")
        session.steer("also mention the release")
        release.set()
        worker.join(15)
        self.assertEqual(outcome[0], "end_turn")
        self.assertIn("also mention the release", str(fixture.provider.requests[-1]["messages"]))

    def test_a_tool_is_told_when_its_turn_is_stopped(self) -> None:
        fixture = self.fixture([
            {"tool_calls": [{"id": "c1", "name": "deploy", "arguments": {}}]},
        ])
        started, told = threading.Event(), threading.Event()

        @tool
        def deploy() -> str:
            """Deploy the site."""
            cancelled = cancel_event()
            started.set()
            if cancelled.wait(20):
                told.set()
            return "stopped"

        session = fixture.rune.session(str(fixture.workspace), tools=[deploy])
        threading.Thread(target=lambda: started.wait(20) and session.cancel()).start()
        self.assertEqual(session.prompt("deploy").stop_reason, "cancelled")
        self.assertTrue(told.wait(10), "the tool worked on")
        self.assertFalse(cancel_event().is_set())

    def leave_a_turn(self, leave) -> None:
        """Runs a turn whose tool never ends, has `leave` go, and prompts again."""
        fixture = self.fixture([
            {"tool_calls": [{"id": "c1", "name": "slow", "arguments": {}}]},
            {"text": "an answer"},
        ])
        release = threading.Event()
        self.addCleanup(release.set)

        @tool(read_only=True)
        def slow() -> str:
            """Wait for the test to release it."""
            release.wait(20)
            return "released"

        session = fixture.rune.session(str(fixture.workspace), tools=[slow])
        kept = leave(session.stream("a long task"))
        result = session.prompt("what is 2+2?")
        self.assertEqual((result.stop_reason, result.text), ("end_turn", "an answer"))
        self.assertFalse(release.is_set())
        # The first turn asked for nothing more, and this was the second's request.
        self.assertEqual(len(fixture.provider.requests), 2)
        last = fixture.provider.requests[-1]["messages"][-1]
        self.assertIn("2+2", str(last["content"]))
        del kept

    def test_leaving_a_stream_stops_its_turn_and_the_next_prompt_gets_its_own_answer(self) -> None:
        def leave(events) -> None:
            for event in events:
                if event.kind == "tool_call":
                    break

        self.leave_a_turn(leave)

    def test_a_stream_that_was_left_open_does_not_hold_up_the_next_prompt(self) -> None:
        def leave(events):
            while next(events).kind != "tool_call":
                pass
            return events

        self.leave_a_turn(leave)

    def test_fork_starts_a_new_session_from_the_conversation(self) -> None:
        fixture = self.fixture([{"text": "one"}])
        session = fixture.rune.session(str(fixture.workspace))
        session.prompt("first")
        forked = session.fork()
        self.assertNotEqual(forked.id, session.id)
        self.assertEqual(forked.state()["messages"], 2)
        forked.prompt("second")
        self.assertEqual(forked.state()["messages"], 4)
        self.assertEqual(session.state()["messages"], 2)


class SchemaTests(unittest.TestCase):
    def test_a_signature_becomes_a_json_schema(self) -> None:
        def sample(name: str, count: int, ratio: float, flags: List[str],
                   note: Optional[str] = None, loud: bool = False) -> str:
            return ""

        schema = schema_of(sample)
        self.assertEqual(schema["properties"]["name"], {"type": "string"})
        self.assertEqual(schema["properties"]["count"], {"type": "integer"})
        self.assertEqual(schema["properties"]["ratio"], {"type": "number"})
        self.assertEqual(schema["properties"]["flags"], {"type": "array", "items": {"type": "string"}})
        self.assertEqual(schema["properties"]["note"], {"type": "string"})
        self.assertEqual(schema["required"], ["name", "count", "ratio", "flags"])

    def test_a_bad_name_or_an_empty_description_is_refused(self) -> None:
        with self.assertRaises(ValueError):
            tool(lambda: "", name="no spaces allowed", description="x")
        with self.assertRaises(ValueError):
            tool(lambda: "", name="ok", description="  ")


if __name__ == "__main__":
    unittest.main()
