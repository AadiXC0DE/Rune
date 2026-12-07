"""Checks action.yml and the example workflows.

Parses with PyYAML when it is installed; otherwise a line-based reader checks
the same structure, so the test needs nothing beyond the standard library.
"""

import re
import unittest
from pathlib import Path
from typing import Dict, List

ROOT = Path(__file__).resolve().parent.parent
ACTION = ROOT / "action.yml"
EXAMPLES = ROOT / "examples"
README = ROOT / "README.md"

DOCUMENTED_INPUTS = {
    "mode",
    "provider",
    "model",
    "api-key",
    "base-url",
    "max-cost",
    "timeout",
    "version",
    "instructions-file",
    "permission-mode",
    "number",
    "base-branch",
    "sandbox",
    "github-token",
}
REQUIRED_INPUTS = {"mode", "provider", "model"}

try:
    import yaml  # type: ignore
except ImportError:  # pragma: no cover - depends on the machine
    yaml = None


def top_level_keys(text: str) -> List[str]:
    return [m.group(1) for m in re.finditer(r"(?m)^([A-Za-z_][\w-]*):", text)]


def block(text: str, key: str, indent: int) -> str:
    """The lines under `key:` at `indent` spaces, up to the next sibling."""
    lines = text.splitlines()
    pad = " " * indent
    out: List[str] = []
    inside = False
    for line in lines:
        if inside:
            if line.strip() and not line.startswith(pad + " ") and not line.startswith(pad + "-"):
                break
            out.append(line)
        elif line.rstrip() == f"{pad}{key}:":
            inside = True
    return "\n".join(out)


def line_inputs(text: str) -> Dict[str, Dict[str, str]]:
    """The inputs and their scalar fields, read line by line."""
    inputs: Dict[str, Dict[str, str]] = {}
    current = None
    for line in block(text, "inputs", 0).splitlines():
        name = re.match(r"^  ([a-z][\w-]*):\s*$", line)
        field = re.match(r"^    ([a-z]+):\s*(.*)$", line)
        if name:
            current = name.group(1)
            inputs[current] = {}
        elif field and current:
            inputs[current][field.group(1)] = field.group(2).strip().strip('"')
    return inputs


class ActionFileTests(unittest.TestCase):
    def setUp(self):
        self.text = ACTION.read_text(encoding="utf-8")

    def test_it_is_plain_text_without_tabs(self):
        self.assertNotIn("\t", self.text)
        self.assertTrue(self.text.isascii())

    def test_it_parses_as_yaml(self):
        if yaml is None:
            self.skipTest("PyYAML is not installed; the line-based checks still run")
        data = yaml.safe_load(self.text)
        self.assertEqual(data["runs"]["using"], "composite")
        self.assertEqual(set(data["inputs"]), DOCUMENTED_INPUTS)
        for name, spec in data["inputs"].items():
            self.assertTrue(spec.get("description"), name)
            self.assertEqual(spec.get("required"), name in REQUIRED_INPUTS, name)
        for step in data["runs"]["steps"]:
            if "run" in step:
                self.assertEqual(step.get("shell"), "bash", step.get("name"))
        self.assertEqual(data["inputs"]["max-cost"]["default"], "0.50")
        self.assertEqual(data["inputs"]["version"]["default"], "latest")

    def test_the_documented_inputs_are_declared(self):
        self.assertEqual(top_level_keys(self.text)[:2], ["name", "description"])
        self.assertIn("runs", top_level_keys(self.text))
        self.assertIn("using: composite", self.text)
        inputs = line_inputs(self.text)
        self.assertEqual(set(inputs), DOCUMENTED_INPUTS)
        for name, fields in inputs.items():
            self.assertTrue(fields.get("description"), name)
            self.assertEqual(fields.get("required") == "true", name in REQUIRED_INPUTS, name)

    def test_inputs_reach_scripts_only_through_the_environment(self):
        # An expression inside a run script is pasted into the shell source,
        # where a crafted value becomes code and a key ends up in the log.
        steps = block(block(self.text, "runs", 0), "steps", 2)
        script_lines = []
        run_indent = None
        for line in steps.splitlines():
            start = re.match(r"^(\s+)(?:- )?run: \|", line)
            if start:
                run_indent = len(start.group(1))
                continue
            indent = len(line) - len(line.lstrip())
            if run_indent is not None and line.strip() and indent <= run_indent:
                run_indent = None
            if run_indent is not None:
                script_lines.append(line)
        self.assertTrue(script_lines)
        for line in script_lines:
            self.assertNotIn("${{", line, line)

    def test_the_api_key_is_passed_as_an_environment_variable(self):
        self.assertIn("RUNE_ACTION_API_KEY: ${{ inputs.api-key }}", self.text)
        self.assertEqual(self.text.count("inputs.api-key"), 1)

    def test_every_input_is_used(self):
        for name in DOCUMENTED_INPUTS:
            self.assertIn(f"inputs.{name}", self.text, name)

    def test_the_readme_documents_every_input(self):
        readme = README.read_text(encoding="utf-8")
        for name in DOCUMENTED_INPUTS:
            self.assertIn(f"`{name}`", readme, name)


class ExampleTests(unittest.TestCase):
    def examples(self):
        found = sorted(EXAMPLES.glob("*.yml"))
        self.assertEqual([p.name for p in found], ["issue-to-pr.yml", "review.yml"])
        return [(p.name, p.read_text(encoding="utf-8")) for p in found]

    def test_no_example_runs_on_pull_request_target(self):
        for name, text in self.examples():
            self.assertNotIn("pull_request_target", text.replace("Do not switch this to pull_request_target", ""), name)

    def test_every_example_declares_its_permissions_and_drops_the_checkout_token(self):
        for name, text in self.examples():
            self.assertIn("\npermissions:\n", text, name)
            self.assertIn("persist-credentials: false", text, name)
            self.assertIn("uses: AadiXC0DE/Rune/packaging/github-action@", text, name)
            self.assertIn("secrets.RUNE_API_KEY", text, name)

    def test_the_review_example_writes_only_pull_requests(self):
        text = dict(self.examples())["review.yml"]
        permissions = block(text, "permissions", 0)
        self.assertIn("contents: read", permissions)
        self.assertIn("pull-requests: write", permissions)
        self.assertNotIn("issues:", permissions)
        self.assertIn("head.repo.full_name == github.repository", text)
        self.assertIn("mode: review", text)

    def test_the_issue_example_writes_what_it_needs(self):
        text = dict(self.examples())["issue-to-pr.yml"]
        permissions = block(text, "permissions", 0)
        for line in ("contents: write", "pull-requests: write", "issues: write"):
            self.assertIn(line, permissions)
        self.assertIn("mode: issue", text)

    def test_examples_parse_as_yaml(self):
        if yaml is None:
            self.skipTest("PyYAML is not installed")
        for name, text in self.examples():
            data = yaml.safe_load(text)
            self.assertIn("jobs", data, name)
            # PyYAML reads the bare key `on` as True.
            self.assertTrue("on" in data or True in data, name)


if __name__ == "__main__":
    unittest.main()
