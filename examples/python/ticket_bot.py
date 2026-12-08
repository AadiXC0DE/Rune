"""Answer a question about support tickets with a tool backed by a dict.

    python examples/python/ticket_bot.py "Is T-7 still open?"

Rune is found through RUNE_BINARY or PATH and uses the provider configured
with `rune connect`.
"""

from __future__ import annotations

import sys
from pathlib import Path

# Lets the example run from a checkout without installing the package.
sys.path.insert(0, str(Path(__file__).resolve().parents[2] / "bindings" / "python"))

from rune_agent import Rune, tool  # noqa: E402

TICKETS = {
    "T-7": "open: the export button does nothing on mobile. Assigned to the web team.",
    "T-9": "closed: login emails were delayed. Fixed in 2.4.1.",
}


@tool(read_only=True)
def lookup_ticket(id: str) -> str:
    """Look a ticket up by its id, such as T-7, and return its status and summary."""
    if id not in TICKETS:
        raise ValueError(f"no ticket {id}")
    return f"{id} is {TICKETS[id]}"


def main() -> int:
    question = sys.argv[1] if len(sys.argv) > 1 else "What is the status of ticket T-7?"
    with Rune() as rune:
        session = rune.session(tools=[lookup_ticket])
        result = session.prompt(question)
        print(result.text)
        return 0 if result.stop_reason == "end_turn" else 1


if __name__ == "__main__":
    sys.exit(main())
