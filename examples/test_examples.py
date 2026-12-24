"""Runs every example against the built binary and a scripted endpoint.

    cargo build -p rune -p rune-sdk --examples
    python -m unittest discover -s examples -p 'test_*.py'

The binary is RUNE_BINARY, else the debug build under CARGO_TARGET_DIR or
target/. The endpoint answers from a script, so no example reaches a network.
"""

from __future__ import annotations

import json
import os
import re
import shlex
import shutil
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path
from typing import Dict, List, Optional

ROOT = Path(__file__).resolve().parents[1]
EXAMPLES = ROOT / "examples"
sys.path.insert(0, str(ROOT / "bindings" / "python" / "tests"))

from scripted_provider import ScriptedProvider  # noqa: E402

EXE = ".exe" if os.name == "nt" else ""
TIMEOUT = 120


def target_dir() -> Path:
    named = os.environ.get("CARGO_TARGET_DIR")
    return Path(named) if named else ROOT / "target"


def binary() -> str:
    """The binary under test: RUNE_BINARY, else the debug build."""
    return os.environ.get("RUNE_BINARY") or str(target_dir() / "debug" / f"rune{EXE}")


def bash() -> Optional[str]:
    """A POSIX shell; on Windows the one that ships with git, never another."""
    if os.name != "nt":
        return shutil.which("bash")
    git = shutil.which("git")
    for parent in Path(git).parents if git else ():
        for candidate in (parent / "bin" / "bash.exe", parent / "usr" / "bin" / "bash.exe"):
            if candidate.exists():
                return str(candidate)
    return None


class Environment:
    """An isolated home, a scratch directory and a scripted provider."""

    def __init__(self, turns: List[Dict]):
        self.dir = tempfile.TemporaryDirectory()
        self.root = Path(self.dir.name)
        self.provider = ScriptedProvider(turns)
        bin_dir = str(Path(binary()).resolve().parent)
        self.env = {
            "HOME": str(self.root / "home"),
            "USERPROFILE": str(self.root / "home"),
            "RUNE_HOME": str(self.root / "state"),
            "XDG_CONFIG_HOME": str(self.root / "config"),
            "XDG_DATA_HOME": str(self.root / "data"),
            "APPDATA": str(self.root / "appdata"),
            "LOCALAPPDATA": str(self.root / "localappdata"),
            "RUNE_PROVIDER": "chat_completions",
            "RUNE_BASE_URL": self.provider.base_url,
            "RUNE_MODEL": "scripted",
            "RUNE_API_KEY_ENV": "RUNE_EXAMPLES_TEST_KEY",
            "RUNE_EXAMPLES_TEST_KEY": "test-key",
            "RUNE_BINARY": binary(),
            "RUNE_BIN": binary(),
            "GIT_AUTHOR_NAME": "Example",
            "GIT_AUTHOR_EMAIL": "example@example.invalid",
            "GIT_COMMITTER_NAME": "Example",
            "GIT_COMMITTER_EMAIL": "example@example.invalid",
            "PATH": bin_dir + os.pathsep + os.environ.get("PATH", ""),
        }
        for name in ("SystemRoot", "windir", "TEMP", "TMP", "PATHEXT", "COMSPEC"):
            if name in os.environ:
                self.env[name] = os.environ[name]

    def directory(self, name: str, files: Optional[Dict[str, str]] = None) -> Path:
        path = self.root / name
        path.mkdir()
        for relative, text in (files or {}).items():
            (path / relative).write_text(text, encoding="utf-8")
        return path

    def repository(self, name: str, committed: Dict[str, str], changed: Dict[str, str]) -> Path:
        """A git repository with one commit and pending, staged changes."""
        path = self.directory(name, committed)
        for arguments in (["init", "-q"], ["config", "core.autocrlf", "false"], ["add", "-A"],
                          ["commit", "-q", "-m", "start"]):
            self.run(["git", *arguments], cwd=path, check=True)
        for relative, text in changed.items():
            (path / relative).write_text(text, encoding="utf-8")
        self.run(["git", "add", "-A"], cwd=path, check=True)
        return path

    def run(self, command: List[str], cwd: Path, check: bool = False,
            env: Optional[Dict[str, str]] = None) -> subprocess.CompletedProcess:
        result = subprocess.run(
            command, cwd=str(cwd), env=env or self.env, capture_output=True,
            text=True, encoding="utf-8", timeout=TIMEOUT,
        )
        if check and result.returncode != 0:
            raise AssertionError(f"{command} exited {result.returncode}: {result.stderr}")
        return result

    def sent(self) -> str:
        """Every message the endpoint received, as one string to search."""
        return json.dumps([request.get("messages") for request in self.provider.requests])

    def offered(self) -> List[str]:
        return [tool["function"]["name"] for tool in self.provider.requests[0].get("tools", [])]

    def close(self) -> None:
        self.provider.close()
        self.dir.cleanup()


class ExampleTest(unittest.TestCase):
    def environment(self, turns: List[Dict]) -> Environment:
        environment = Environment(turns)
        self.addCleanup(environment.close)
        return environment

    def assertRan(self, result: subprocess.CompletedProcess, code: int = 0) -> None:
        self.assertEqual(result.returncode, code, f"stdout:\n{result.stdout}\nstderr:\n{result.stderr}")

    def shell(self) -> str:
        found = bash()
        if found is None:
            self.skipTest("no POSIX shell: install bash (on Windows, the one git ships)")
        return found


class PythonExamples(ExampleTest):
    def test_fix_tests_offers_the_notes_and_streams_the_answer(self) -> None:
        environment = self.environment([
            {"tool_calls": [{"id": "c1", "name": "project_notes", "arguments": {}}]},
            {"text": "The parser now strips whitespace, and the tests pass."},
        ])
        workspace = environment.directory("project", {"NOTES.md": "Run the tests with `make check`.\n"})
        result = environment.run(
            [sys.executable, str(EXAMPLES / "python" / "fix_tests.py"), str(workspace)], cwd=environment.root
        )
        self.assertRan(result)
        self.assertIn("The parser now strips whitespace, and the tests pass.", result.stdout)
        self.assertTrue(result.stdout.rstrip().endswith("stop reason: end_turn"), result.stdout)
        self.assertIn("project_notes", environment.offered())
        self.assertIn("make the failing tests pass", environment.sent())
        self.assertIn("make check", environment.sent())

    def test_fix_tests_needs_a_workspace(self) -> None:
        environment = self.environment([{"text": "unused"}])
        result = environment.run([sys.executable, str(EXAMPLES / "python" / "fix_tests.py")], cwd=environment.root)
        self.assertRan(result, 2)
        self.assertIn("usage: fix_tests.py <workspace>", result.stderr)

    def test_ticket_bot_answers_from_the_tool(self) -> None:
        environment = self.environment([
            {"tool_calls": [{"id": "c1", "name": "lookup_ticket", "arguments": {"id": "T-7"}}]},
            {"text": "T-7 is open and assigned to the web team."},
        ])
        result = environment.run(
            [sys.executable, str(EXAMPLES / "python" / "ticket_bot.py"), "Is T-7 still open?"],
            cwd=environment.directory("bot"),
        )
        self.assertRan(result)
        self.assertEqual(result.stdout.strip(), "T-7 is open and assigned to the web team.")
        self.assertIn("lookup_ticket", environment.offered())
        self.assertIn("Is T-7 still open?", environment.sent())
        self.assertIn("the export button does nothing on mobile", environment.sent())

    def test_ticket_bot_reports_an_unknown_ticket_to_the_model(self) -> None:
        environment = self.environment([
            {"tool_calls": [{"id": "c1", "name": "lookup_ticket", "arguments": {"id": "T-404"}}]},
            {"text": "There is no ticket T-404."},
        ])
        result = environment.run(
            [sys.executable, str(EXAMPLES / "python" / "ticket_bot.py"), "What about T-404?"],
            cwd=environment.directory("bot"),
        )
        self.assertRan(result)
        self.assertIn("no ticket T-404", environment.sent())


class FirstFix(ExampleTest):
    def unittest(self, folder: Path) -> subprocess.CompletedProcess:
        return subprocess.run([sys.executable, "-B", "-m", "unittest"], cwd=str(folder), capture_output=True,
                              text=True, encoding="utf-8", timeout=TIMEOUT)

    def test_one_test_fails_and_a_session_that_fixes_it_changes_the_code_alone(self) -> None:
        source = EXAMPLES / "first-fix"
        files = {name: (source / name).read_text(encoding="utf-8") for name in ("bill.py", "test_bill.py")}
        environment = self.environment([
            {"tool_calls": [{"id": "c1", "name": "read_file", "arguments": {"path": "bill.py"}}]},
            {"tool_calls": [{"id": "c2", "name": "edit_file", "arguments": {
                "path": "bill.py",
                "old_string": "    return [total // people] * people",
                "new_string": "    share, left = divmod(total, people)\n"
                              "    return [share + (person < left) for person in range(people)]",
            }}]},
            {"text": "Fixed."},
        ])
        project = environment.repository("first-fix", files, {})
        before = self.unittest(project)
        self.assertNotEqual(before.returncode, 0)
        self.assertIn("test_every_cent_is_paid", before.stderr)
        self.assertIn("Ran 3 tests", before.stderr)
        self.assertIn("FAILED (failures=1)", before.stderr)

        sentence = re.search(r'(?m)^rune "([^"]+)"$', (source / "README.md").read_text(encoding="utf-8"))
        assert sentence is not None
        self.assertRan(environment.run([binary(), "ask", sentence[1]], cwd=project))
        after = self.unittest(project)
        self.assertEqual(after.returncode, 0, after.stderr)
        self.assertEqual((project / "test_bill.py").read_text(encoding="utf-8"), files["test_bill.py"])


class RustExample(ExampleTest):
    def run_example(self, key: Optional[str]) -> None:
        program = target_dir() / "debug" / "examples" / f"host_tool{EXE}"
        self.assertTrue(program.exists(), f"build it first: cargo build -p rune-sdk --examples ({program})")
        environment = self.environment([
            {"tool_calls": [{"id": "c1", "name": "lookup_order", "arguments": {"id": "A-17"}}]},
            {"text": "Order A-17 left the warehouse on Monday."},
        ])
        env = dict(environment.env)
        env.pop("RUNE_API_KEY", None)
        if key is not None:
            env["RUNE_API_KEY"] = key
        result = environment.run([str(program), "Where is order A-17?"], cwd=environment.root, env=env)
        self.assertRan(result)
        lines = result.stdout.splitlines()
        self.assertEqual(lines, [
            "Order A-17 left the warehouse on Monday.",
            "stop reason: end_turn",
            "tool call: lookup_order",
        ])
        self.assertIn("lookup_order", environment.offered())
        self.assertIn("A-17 left the warehouse on Monday.", environment.sent())

    def test_host_tool_with_a_key(self) -> None:
        self.run_example("test-key")

    def test_host_tool_against_a_local_server_without_a_key(self) -> None:
        self.run_example(None)


class CommandLineRecipes(ExampleTest):
    def test_an_offline_run_still_reaches_a_local_server(self) -> None:
        environment = self.environment([{"text": "answered offline"}])
        workspace = environment.directory("project")
        result = environment.run([binary(), "--offline", "ask", "--json", "--no-save", "say hi"], cwd=workspace)
        self.assertRan(result)
        self.assertEqual(json.loads(result.stdout)["stop_reason"], "end_turn")

    def test_batch_script_runs_each_repository(self) -> None:
        environment = self.environment([{"text": "renamed"}])
        first = environment.directory("api")
        second = environment.directory("web")
        result = environment.run(
            [self.shell(), str(EXAMPLES / "batch" / "each-repo.sh"), "rename timeout_s to timeout_ms",
             str(first), str(second)],
            cwd=environment.root,
        )
        self.assertRan(result)
        self.assertEqual(result.stdout.splitlines(), ["api: exit 0", "web: exit 0"])
        for name in ("api", "web"):
            saved = json.loads((environment.root / "rune-results" / f"{name}.json").read_text(encoding="utf-8"))
            self.assertEqual(saved["stop_reason"], "end_turn")
        self.assertEqual(len(environment.provider.requests), 2)

    def test_pre_commit_hook_prints_the_review_and_lets_the_commit_go(self) -> None:
        environment = self.environment([{"text": "app.py: the new branch has no test."}])
        repository = environment.repository(
            "repo", {"app.py": "def f(x):\n    return x\n"},
            {"app.py": "def f(x):\n    if x < 0:\n        return 0\n    return x\n"},
        )
        result = environment.run([self.shell(), str(EXAMPLES / "hooks" / "pre-commit")], cwd=repository)
        self.assertRan(result)
        self.assertIn("app.py: the new branch has no test.", result.stdout)
        self.assertIn("about to be committed", environment.sent())
        self.assertIn("if x < 0", environment.sent())

    def test_pre_commit_hook_does_nothing_without_staged_changes(self) -> None:
        environment = self.environment([{"text": "unused"}])
        repository = environment.repository("repo", {"app.py": "x = 1\n"}, {})
        result = environment.run([self.shell(), str(EXAMPLES / "hooks" / "pre-commit")], cwd=repository)
        self.assertRan(result)
        self.assertEqual(environment.provider.requests, [])


class WorkflowExample(ExampleTest):
    PATH = EXAMPLES / "ci" / "fix-failing-tests.yml"

    def test_the_workflow_has_the_required_shape(self) -> None:
        text = self.PATH.read_text(encoding="utf-8")
        self.assertNotIn("\t", text)
        top = re.findall(r"^([a-z]+):", text, flags=re.MULTILINE)
        self.assertEqual(top, ["name", "on", "permissions", "jobs"])
        for line in text.splitlines():
            if line.strip() and not line.lstrip().startswith("#"):
                self.assertEqual((len(line) - len(line.lstrip(" "))) % 2, 0, line)
        self.assertRegex(text, r"(?m)^    runs-on: ubuntu-latest$")
        self.assertRegex(text, r"(?m)^    steps:$")
        self.assertIn("curl -fsSL https://rune.heyaadi.com/install.sh | sh", text)
        self.assertIn("uses: actions/upload-artifact@v4", text)
        self.assertRegex(text, r"if: steps\.tests\.outcome == 'failure'")
        for flag in re.findall(r"--[a-z-]+", self.ask_line(text)):
            self.assertIn(f"`{flag}", (ROOT / "COMMANDS.md").read_text(encoding="utf-8"), flag)

    @staticmethod
    def ask_line(text: str) -> str:
        lines = [line.strip() for line in text.splitlines() if line.strip().startswith("rune ") and " ask " in line]
        assert len(lines) == 1, lines
        return lines[0]

    def test_the_workflow_commands_run_as_written(self) -> None:
        environment = self.environment([{"text": "The tests pass now."}])
        workspace = environment.directory("project")
        config = environment.root / "config.toml"
        config.write_text(
            '[models.chat_completions]\nid = "scripted"\nprices = { input = 280000, output = 420000 }\n',
            encoding="utf-8",
        )
        env = dict(environment.env, RUNE_CONFIG=str(config))
        command = shlex.split(self.ask_line(self.PATH.read_text(encoding="utf-8")).split(" > ")[0])
        self.assertEqual(command[0], "rune")
        result = environment.run([binary(), *command[1:]], cwd=workspace, env=env)
        self.assertRan(result)
        outcome = json.loads(result.stdout)
        self.assertEqual(outcome["stop_reason"], "end_turn")
        self.assertIn("make the failing tests pass without editing the tests", environment.sent())

        exported = environment.run([binary(), "session", "export", "last"], cwd=workspace, env=env)
        self.assertRan(exported)
        records = [json.loads(line) for line in exported.stdout.splitlines() if line.strip()]
        self.assertTrue(records)
        self.assertIn("The tests pass now.", exported.stdout)


class AcpConfigurations(ExampleTest):
    def entries(self):
        zed = json.loads((EXAMPLES / "acp" / "zed-settings.json").read_text(encoding="utf-8"))
        generic = json.loads((EXAMPLES / "acp" / "acp-client.json").read_text(encoding="utf-8"))
        return [zed["agent_servers"]["Rune"], *generic["agents"]]

    def test_each_configured_command_answers_initialize(self) -> None:
        environment = self.environment([{"text": "unused"}])
        workspace = environment.directory("project")
        for entry in self.entries():
            with self.subTest(args=entry["args"]):
                self.assertEqual(entry["command"], "rune")
                process = subprocess.run(
                    [binary(), *entry["args"]], cwd=str(workspace),
                    env=dict(environment.env, **entry.get("env", {})),
                    input=json.dumps({"jsonrpc": "2.0", "id": 1, "method": "initialize",
                                      "params": {"protocolVersion": 1, "clientCapabilities": {}}}) + "\n",
                    capture_output=True, text=True, encoding="utf-8", timeout=TIMEOUT,
                )
                replies = [json.loads(line) for line in process.stdout.splitlines() if line.strip()]
                self.assertTrue(replies, process.stderr)
                self.assertEqual(replies[0]["id"], 1)
                self.assertEqual(replies[0]["result"]["protocolVersion"], 1)


if __name__ == "__main__":
    unittest.main()
