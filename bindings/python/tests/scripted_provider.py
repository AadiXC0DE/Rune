"""A chat completions endpoint that answers from a script, for the package's tests."""

from __future__ import annotations

import json
import threading
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from typing import Any, Dict, List


class ScriptedProvider:
    """Serves one scripted turn per request; the last turn repeats.

    A turn is ``{"text": "..."}`` or ``{"tool_calls": [{"id", "name", "arguments"}]}``.
    """

    def __init__(self, turns: List[Dict[str, Any]]):
        self.turns = turns
        self.requests: List[Dict[str, Any]] = []
        provider = self

        class Handler(BaseHTTPRequestHandler):
            def log_message(self, *_: Any) -> None:
                pass

            def do_POST(self) -> None:  # noqa: N802 - the server's method name
                length = int(self.headers.get("content-length", "0"))
                body = json.loads(self.rfile.read(length) or b"{}")
                provider.requests.append(body)
                index = min(len(provider.requests) - 1, len(provider.turns) - 1)
                payload = _stream(provider.turns[index])
                self.send_response(200)
                self.send_header("content-type", "text/event-stream")
                self.send_header("content-length", str(len(payload)))
                self.end_headers()
                self.wfile.write(payload)

            def do_GET(self) -> None:  # noqa: N802
                self.send_response(404)
                self.send_header("content-length", "0")
                self.end_headers()

        self._server = ThreadingHTTPServer(("127.0.0.1", 0), Handler)
        self._thread = threading.Thread(target=self._server.serve_forever, daemon=True)
        self._thread.start()

    @property
    def base_url(self) -> str:
        host, port = self._server.server_address[:2]
        return f"http://{host}:{port}/v1"

    def close(self) -> None:
        self._server.shutdown()
        self._server.server_close()


def _stream(turn: Dict[str, Any]) -> bytes:
    events: List[Dict[str, Any]] = [{"choices": [{"index": 0, "delta": {"role": "assistant"}}]}]
    if "text" in turn:
        events.append({"choices": [{"index": 0, "delta": {"content": turn["text"]}}]})
    calls = turn.get("tool_calls", [])
    for position, call in enumerate(calls):
        events.append({"choices": [{"index": 0, "delta": {"tool_calls": [{
            "index": position,
            "id": call["id"],
            "type": "function",
            "function": {"name": call["name"], "arguments": json.dumps(call.get("arguments", {}))},
        }]}}]})
    finish = "tool_calls" if calls else "stop"
    events.append({"choices": [{"index": 0, "delta": {}, "finish_reason": finish}]})
    events.append({"choices": [], "usage": {"prompt_tokens": 12, "completion_tokens": 3}})
    out = "".join(f"data: {json.dumps(event)}\n\n" for event in events) + "data: [DONE]\n\n"
    return out.encode("utf-8")
