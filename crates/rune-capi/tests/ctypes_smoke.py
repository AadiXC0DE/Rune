"""The built C library through ctypes, against a scripted endpoint.

Build it first with `cargo build -p rune-capi`, then run
`python crates/rune-capi/tests/ctypes_smoke.py`. RUNE_CAPI_LIBRARY names the
library file directly; otherwise it is looked up in the cargo target directory.
"""

from __future__ import annotations

import ctypes
import json
import os
import queue
import sys
import tempfile
import unittest
from pathlib import Path
from typing import Any, Dict, Optional

ROOT = Path(__file__).resolve().parents[3]
sys.path.insert(0, str(ROOT / "bindings" / "python" / "tests"))

from scripted_provider import ScriptedProvider  # noqa: E402

FRAME_TIMEOUT = 30.0

CALLBACK = ctypes.CFUNCTYPE(None, ctypes.c_void_p, ctypes.c_char_p)


def library_path() -> Optional[Path]:
    """The library under test, or None when it has not been built."""
    named = os.environ.get("RUNE_CAPI_LIBRARY")
    if named:
        return Path(named)
    if sys.platform == "win32":
        name = "rune_capi.dll"
    elif sys.platform == "darwin":
        name = "librune_capi.dylib"
    else:
        name = "librune_capi.so"
    target = Path(os.environ.get("CARGO_TARGET_DIR") or ROOT / "target")
    # A plain build puts the library in the profile directory; `cargo test`
    # leaves it in the profile's deps directory only.
    for profile in ("debug", "release"):
        for candidate in (target / profile / name, target / profile / "deps" / name):
            if candidate.is_file():
                return candidate
    return None


def load(path: Path) -> ctypes.CDLL:
    lib = ctypes.CDLL(str(path))
    lib.rune_open.argtypes = [ctypes.c_char_p]
    lib.rune_open.restype = ctypes.c_void_p
    lib.rune_set_callback.argtypes = [ctypes.c_void_p, CALLBACK, ctypes.c_void_p]
    lib.rune_set_callback.restype = ctypes.c_int
    lib.rune_send.argtypes = [ctypes.c_void_p, ctypes.c_char_p]
    lib.rune_send.restype = ctypes.c_int
    lib.rune_close.argtypes = [ctypes.c_void_p]
    lib.rune_close.restype = None
    lib.rune_last_error.argtypes = []
    lib.rune_last_error.restype = ctypes.c_void_p
    lib.rune_free_string.argtypes = [ctypes.c_void_p]
    lib.rune_free_string.restype = None
    lib.rune_version.argtypes = []
    lib.rune_version.restype = ctypes.c_char_p
    lib.rune_abi_version.argtypes = []
    lib.rune_abi_version.restype = ctypes.c_int
    return lib


def last_error(lib: ctypes.CDLL) -> str:
    raw = lib.rune_last_error()
    if not raw:
        return ""
    try:
        return ctypes.string_at(raw).decode("utf-8")
    finally:
        lib.rune_free_string(raw)


class CtypesSmoke(unittest.TestCase):
    def setUp(self) -> None:
        path = library_path()
        if path is None or not path.is_file():
            self.skipTest(
                "the rune-capi library is not built; run `cargo build -p rune-capi` "
                "or set RUNE_CAPI_LIBRARY"
            )
        self.lib = load(path)
        self.dir = tempfile.TemporaryDirectory()
        self.addCleanup(self.dir.cleanup)
        self.workspace = Path(self.dir.name) / "workspace"
        self.workspace.mkdir()
        self.frames: "queue.Queue[Dict[str, Any]]" = queue.Queue()

    def next_frame(self) -> Dict[str, Any]:
        return self.frames.get(timeout=FRAME_TIMEOUT)

    def wait_for(self, wanted) -> Dict[str, Any]:
        while True:
            frame = self.next_frame()
            if wanted(frame):
                return frame

    def send(self, handle: int, frame: Dict[str, Any]) -> None:
        code = self.lib.rune_send(handle, json.dumps(frame).encode("utf-8"))
        self.assertEqual(code, 0, last_error(self.lib))

    def test_one_prompt_with_a_host_tool(self) -> None:
        self.assertEqual(self.lib.rune_abi_version(), 1)
        self.assertTrue(self.lib.rune_version().decode("ascii"))

        provider = ScriptedProvider([
            {"tool_calls": [{"id": "c1", "name": "lookup_ticket", "arguments": {"id": "T-7"}}]},
            {"text": "found it"},
        ])
        self.addCleanup(provider.close)

        self.assertIsNone(self.lib.rune_open(b"{"))
        self.assertIn("options_json is not valid", last_error(self.lib))

        options = {
            "baseUrl": provider.base_url,
            "apiKey": "test-key",
            "model": "scripted",
            "workspace": str(self.workspace),
            "mode": "ask",
            "stateDir": self.dir.name,
            "logFile": str(Path(self.dir.name) / "diagnostics.log"),
        }
        handle = self.lib.rune_open(json.dumps(options).encode("utf-8"))
        self.assertTrue(handle, last_error(self.lib))

        def on_frame(_user: Optional[int], frame: bytes) -> None:
            self.frames.put(json.loads(frame.decode("utf-8")))

        callback = CALLBACK(on_frame)
        try:
            self.assertEqual(self.lib.rune_set_callback(handle, callback, None), 0)
            self.send(handle, {"jsonrpc": "2.0", "id": 1, "method": "initialize",
                               "params": {"protocolVersion": 1, "clientCapabilities": {}}})
            initialized = self.wait_for(lambda frame: frame.get("id") == 1)
            self.assertEqual(initialized["result"]["protocolVersion"], 1)

            tools = [{
                "name": "lookup_ticket",
                "description": "Look a ticket up in the tracker.",
                "readOnly": True,
                "inputSchema": {"type": "object", "properties": {"id": {"type": "string"}},
                                "required": ["id"]},
            }]
            self.send(handle, {"jsonrpc": "2.0", "id": 2, "method": "session/new", "params": {
                "cwd": str(self.workspace), "mcpServers": [],
                "_meta": {"rune": {"tools": tools}}}})
            opened = self.wait_for(lambda frame: frame.get("id") == 2)
            session = opened["result"]["sessionId"]

            self.send(handle, {"jsonrpc": "2.0", "id": 3, "method": "session/prompt", "params": {
                "sessionId": session, "prompt": [{"type": "text", "text": "check T-7"}]}})
            text = []
            while True:
                frame = self.next_frame()
                if frame.get("method") == "_rune/tool/call":
                    self.assertEqual(frame["params"]["arguments"], {"id": "T-7"})
                    self.send(handle, {"jsonrpc": "2.0", "id": frame["id"], "result": {
                        "content": [{"type": "text", "text": "ticket is open"}]}})
                    continue
                if frame.get("method") == "session/update":
                    update = frame["params"]["update"]
                    if update.get("sessionUpdate") == "agent_message_chunk":
                        text.append(update["content"]["text"])
                    continue
                if frame.get("id") == 3:
                    self.assertEqual(frame["result"]["stopReason"], "end_turn", frame)
                    break
            self.assertEqual("".join(text), "found it")
            self.assertIn("ticket is open", json.dumps(provider.requests[-1]))
        finally:
            self.lib.rune_close(handle)


if __name__ == "__main__":
    unittest.main()
