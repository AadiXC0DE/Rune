"""Run Rune coding-agent sessions from Python.

The package drives a local `rune` binary through `rune rpc` and has no
dependencies outside the standard library.
"""

from ._client import (
    Approval,
    Event,
    PermissionRequest,
    Rune,
    RuneError,
    Session,
    TurnResult,
    find_binary,
)
from ._tools import Tool, cancel_event, schema_of, tool

__version__ = "0.1.18"

__all__ = [
    "Approval",
    "Event",
    "PermissionRequest",
    "Rune",
    "RuneError",
    "Session",
    "Tool",
    "TurnResult",
    "cancel_event",
    "find_binary",
    "schema_of",
    "tool",
    "__version__",
]
