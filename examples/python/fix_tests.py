"""Ask Rune to make a project's failing tests pass, streaming what it says.

    python examples/python/fix_tests.py /path/to/project

The session can read NOTES.md in the project through the project_notes tool.
Rune is found through RUNE_BINARY or PATH and uses the provider configured
with `rune connect`.
"""

from __future__ import annotations

import sys
from pathlib import Path

# Lets the example run from a checkout without installing the package.
sys.path.insert(0, str(Path(__file__).resolve().parents[2] / "bindings" / "python"))

from rune_agent import Rune, tool  # noqa: E402


def main() -> int:
    if len(sys.argv) != 2:
        print("usage: fix_tests.py <workspace>", file=sys.stderr)
        return 2
    workspace = Path(sys.argv[1]).resolve()

    @tool(read_only=True)
    def project_notes() -> str:
        """Return the project's notes: how to run the tests and what to avoid."""
        notes = workspace / "NOTES.md"
        return notes.read_text(encoding="utf-8") if notes.exists() else "There are no notes."

    def approve(request) -> bool:
        print(f"\n[approved {request.tool}: {request.title}]", file=sys.stderr)
        return True

    with Rune(cwd=str(workspace)) as rune:
        session = rune.session(str(workspace), tools=[project_notes], approve=approve)
        result = None
        for item in session.stream("make the failing tests pass"):
            if getattr(item, "kind", None) == "text":
                print(item.text, end="", flush=True)
            elif hasattr(item, "stop_reason"):
                result = item
        print()
        print(f"stop reason: {result.stop_reason}")
        return 0 if result.stop_reason == "end_turn" else 1


if __name__ == "__main__":
    sys.exit(main())
