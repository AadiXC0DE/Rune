#!/usr/bin/env python3
"""A fake model API for testing the benchmark kit offline.

Serves chat completions, Anthropic messages and Responses streams with fixed usage numbers.

`serve(anthropic=Anthropic(...))` answers `/v1/messages` the way Anthropic does instead: it wants
the right key, keeps a prompt cache by the published rules (explicit breakpoints, a least length,
a lifetime), reports the usage in the same fields and events, asks for a few shell commands before
it answers, and keeps a bill of its own that the meter's can be checked against.
"""

import argparse
import hashlib
import json
import re
import signal
import sys
import threading
import time
import uuid
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

CHAT_USAGE = {
    "prompt_tokens": 100,
    "completion_tokens": 7,
    "prompt_tokens_details": {"cached_tokens": 40},
    "completion_tokens_details": {"reasoning_tokens": 3},
}
RESPONSES_USAGE = {
    "input_tokens": 100,
    "input_tokens_details": {"cached_tokens": 60, "cache_write_tokens": 0},
    "output_tokens": 9,
    "output_tokens_details": {"reasoning_tokens": 4},
}
# A command a request names in backticks. A dry run has the model run each of them, so that the
# obstacle of a task is met.
NAMED_COMMAND = re.compile(r"`((?:cargo|node|npm|python3|sh) [^`\n]+)`")
# What a dry run has the model do: look around, read, and do the kit's own two test tasks.
DRY_RUN_PLAN = (
    "ls -a",
    "cat ./*.* 2>/dev/null | head -c 8000",
    "if [ -f value.txt ]; then echo 2 > value.txt; fi",
)


def _sse(events):
    out = b""
    for name, obj in events:
        data = obj if isinstance(obj, str) else json.dumps(obj, separators=(",", ":"))
        head = "event: %s\n" % name if name else ""
        out += ("%sdata: %s\n\n" % (head, data)).encode()
    return out


def _chat_stream(reply, include_usage):
    base = {"id": "fake-1", "object": "chat.completion.chunk", "model": "fake"}

    def chunk(delta, finish=None):
        c = dict(base)
        c["choices"] = [{"index": 0, "delta": delta, "finish_reason": finish}]
        return (None, c)

    events = [
        chunk({"role": "assistant"}),
        chunk({"content": reply}),
        chunk({}, "stop"),
    ]
    if include_usage:
        u = dict(base)
        u["choices"] = []
        u["usage"] = CHAT_USAGE
        events.append((None, u))
    events.append((None, "[DONE]"))
    return _sse(events)


def _anthropic_stream(block, start_usage, output_tokens, model="fake"):
    """The events of one reply made of a single text or tool_use block."""
    if block["type"] == "tool_use":
        empty = dict(block, input={})
        delta = {"type": "input_json_delta", "partial_json": json.dumps(block["input"])}
    else:
        empty = {"type": "text", "text": ""}
        delta = {"type": "text_delta", "text": block["text"]}
    # Every reply has its own id: a client may join two that share one.
    message = {"id": "msg_" + uuid.uuid4().hex, "type": "message", "role": "assistant", "model": model, "content": [],
               "stop_reason": None, "stop_sequence": None, "usage": start_usage}
    stop = "tool_use" if block["type"] == "tool_use" else "end_turn"
    events = [
        {"type": "message_start", "message": message},
        {"type": "content_block_start", "index": 0, "content_block": empty},
        {"type": "ping"},
        {"type": "content_block_delta", "index": 0, "delta": delta},
        {"type": "content_block_stop", "index": 0},
        {"type": "message_delta", "delta": {"stop_reason": stop, "stop_sequence": None},
         "usage": {
            "output_tokens": output_tokens, "output_tokens_details": {"thinking_tokens": 2}}},
        {"type": "message_stop"},
    ]
    return _sse([(event["type"], event) for event in events])


FIXED_ANTHROPIC_USAGE = {
    "input_tokens": 10,
    "cache_read_input_tokens": 80,
    "cache_creation_input_tokens": 5,
    "output_tokens": 1,
}


class Anthropic:
    """The rules of Anthropic's Messages API that decide what a run costs.

    A token is `token_bytes` bytes. The cache follows the published rules: only a
    block marked with `cache_control` ends a stored prefix, a prefix under `least` tokens is not
    stored, a request finds the longest stored prefix that ends at most 20 blocks before one of
    its own marks, and a use renews the lifetime.
    """

    LIFETIME_S = {"5m": 300, "1h": 3600}

    def __init__(self, key=None, plan=(), least=512, clock=time.monotonic, openings=(),
                 token_bytes=4):
        self.key, self.plan, self.least, self.clock = key, list(plan), least, clock
        # The beginnings of the messages of conversations: the plan starts again with each of them.
        self.openings, self.token_bytes = list(openings), token_bytes
        self.stored = {}
        self.lock = threading.Lock()
        self.bill = {"requests": 0, "input_tokens": 0, "cache_read_input_tokens": 0,
                     "ephemeral_5m_input_tokens": 0, "ephemeral_1h_input_tokens": 0, "output_tokens": 0}

    def refuse(self, headers, request):
        """(status, error type, message) for a request the real service would refuse, or None."""
        if self.key is not None and headers.get("x-api-key") != self.key:
            return 401, "authentication_error", "invalid x-api-key"
        if not headers.get("anthropic-version"):
            return 400, "invalid_request_error", "anthropic-version: header is required"
        for field in ("model", "max_tokens", "messages"):
            if field not in request:
                return 400, "invalid_request_error", "%s: Field required" % field
        return None

    @staticmethod
    def blocks(request):
        """Every block in the order the cache sees them, as (content, lifetime of its mark)."""
        def lifetime(block):
            mark = block.get("cache_control") if isinstance(block, dict) else None
            return (mark.get("ttl") or "5m") if mark else None

        out = [("tool", tool) for tool in request.get("tools") or []]
        system = request.get("system") or []
        out += [("system", b) for b in ([system] if isinstance(system, str) else system)]
        for message in request["messages"]:
            content = message["content"]
            # A plain string is the same prompt as one block of text.
            content = [{"type": "text", "text": content}] if isinstance(content, str) else content
            out += [(message["role"], b) for b in content]
        found = []
        for place, block in out:
            bare = {k: v for k, v in block.items() if k != "cache_control"} if isinstance(block, dict) else block
            found.append((place + json.dumps(bare, sort_keys=True), lifetime(block)))
        if request.get("cache_control") and found:
            found[-1] = (found[-1][0], request["cache_control"].get("ttl") or "5m")
        return found

    def usage(self, request):
        now, total, running = self.clock(), 0, hashlib.sha256()
        prefixes = []
        for text, lifetime in self.blocks(request):
            running.update(text.encode() + b"\0")
            total += (len(text.encode()) + self.token_bytes - 1) // self.token_bytes
            prefixes.append((running.hexdigest(), total, lifetime))
        marks = [i for i, p in enumerate(prefixes) if p[2] and p[1] >= self.least]
        with self.lock:
            read, used = 0, None
            for mark in marks:
                for i in range(mark, max(mark - 20, -1), -1):
                    entry = self.stored.get(prefixes[i][0])
                    if entry and entry["until"] > now:
                        if prefixes[i][1] > read:
                            read, used = prefixes[i][1], entry
                        break
            if used:
                used["until"] = now + used["life"]
            written = {"5m": 0, "1h": 0}
            reached = read
            for mark in marks:
                name, size, lifetime = prefixes[mark]
                life = self.LIFETIME_S[lifetime]
                self.stored[name] = {"until": now + life, "life": life}
                if size > reached:
                    written[lifetime] += size - reached
                    reached = size
        return {
            "input_tokens": total - reached,
            "cache_creation_input_tokens": sum(written.values()),
            "cache_read_input_tokens": read,
            "cache_creation": {"ephemeral_5m_input_tokens": written["5m"],
                               "ephemeral_1h_input_tokens": written["1h"]},
            "output_tokens": 1, "service_tier": "standard", "inference_geo": "global",
        }

    def next_block(self, request, reply):
        """A shell command from the plan while there is one and a tool to run it with."""
        def words(message):
            content = message["content"]
            return "\n".join(b if isinstance(b, str) else b.get("text") or ""
                             for b in ([content] if isinstance(content, str) else content))

        messages = request["messages"]
        asked = [i for i, m in enumerate(messages) if m["role"] == "user"][:1]
        if self.openings:
            told = [i for i in range(len(messages)) if messages[i]["role"] == "user" and any(
                opening in words(messages[i]) for opening in self.openings)]
            newest = next((m["content"] for m in reversed(messages) if m["role"] == "user"), "")
            final = newest if isinstance(newest, str) or not newest else newest[-1].get("text") or ""
            if "summar" in final.lower() and "tool" in final.lower() and not any(
                    opening in final for opening in self.openings):
                # The agent shortens the conversation: it asks for a summary and wants no tool called.
                # It may ask at the end of a new message. Some want their own headings back.
                heads = [line for line in final.splitlines() if line.startswith("## ")]
                filled = "\n\n".join("%s\n- %s" % (head, reply) for head in heads)
                return {"type": "text", "text": filled or "<summary>%s</summary>" % reply}
            asked = told[-1:] or asked
        done = sum(1 for m in messages[asked[0] if self.openings and asked else 0:] if m["role"] == "assistant")
        plan = self.plan
        if plan:
            plan = plan + NAMED_COMMAND.findall("\n".join(words(messages[i]) for i in asked))
        names = [tool.get("name") for tool in request.get("tools") or []]
        for name in ("shell", "Bash", "bash"):
            if name in names and done < len(plan):
                given = {"command": plan[done]}
                if name == "shell":
                    given["action"] = "run"
                return {"type": "tool_use", "id": "toolu_" + uuid.uuid4().hex, "name": name, "input": given}
        return {"type": "text", "text": reply}

    def answer(self, request, reply):
        usage, block = self.usage(request), self.next_block(request, reply)
        output = len(json.dumps(block)) // 4 + 1
        with self.lock:
            self.bill["requests"] += 1
            self.bill["output_tokens"] += output
            for key in ("input_tokens", "cache_read_input_tokens"):
                self.bill[key] += usage[key]
            for key, count in usage["cache_creation"].items():
                self.bill[key] += count
        return _anthropic_stream(block, usage, output, request["model"])


def _responses_stream(reply):
    return _sse(
        [
            ("response.created", {"type": "response.created", "response": {"id": "fake-1"}}),
            (
                "response.output_text.delta",
                {"type": "response.output_text.delta", "delta": reply},
            ),
            (
                "response.completed",
                {
                    "type": "response.completed",
                    "response": {"id": "fake-1", "status": "completed", "usage": RESPONSES_USAGE},
                },
            ),
        ]
    )


class Handler(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"

    def log_message(self, *args):
        pass

    def _send(self, status, body, ctype):
        # Some tests want a reply that comes slowly or stops halfway.
        slow, cut = (float(self.headers.get(h) or 0) for h in ("x-fake-delay", "x-fake-cut"))
        self.send_response(status)
        self.send_header("content-type", ctype)
        self.send_header("content-length", str(len(body)))
        self.send_header("connection", "close")
        self.end_headers()
        self.close_connection = True
        half = len(body) // 2
        self.wfile.write(body[:half])
        self.wfile.flush()
        time.sleep(slow)
        if not cut:
            self.wfile.write(body[half:])

    def _json(self, status, obj):
        self._send(status, json.dumps(obj, separators=(",", ":")).encode(), "application/json")

    def _read_body(self):
        n = int(self.headers.get("content-length") or 0)
        return self.rfile.read(n) if n else b""

    def _fail_if_asked(self):
        status = self.headers.get("x-fake-status")
        if status is None:
            return False
        self._json(int(status), {"error": {"message": "failure for key sk-fakefakefake1234"}})
        return True

    def do_GET(self):
        if self.path == "/_last":
            self._json(200, self.server.last or {})
            return
        if self._fail_if_asked():
            return
        self._json(200, {"data": [{"id": "fake"}], "has_more": False})

    def do_POST(self):
        body = self._read_body()
        self.server.last = {
            "path": self.path,
            "headers": {k.lower(): v for k, v in self.headers.items()},
            "body": body.decode("utf-8", "replace"),
        }
        if self._fail_if_asked():
            return
        path = self.path.split("?", 1)[0]
        reply = self.server.reply
        try:
            req = json.loads(body)
        except ValueError:
            req = {}
        if not isinstance(req, dict):
            req = {}
        if path.endswith("chat/completions"):
            if req.get("stream") is True:
                opts = req.get("stream_options")
                include = isinstance(opts, dict) and opts.get("include_usage") is True
                self._send(200, _chat_stream(reply, include), "text/event-stream")
            else:
                self._json(
                    200,
                    {
                        "id": "fake-1",
                        "object": "chat.completion",
                        "model": "fake",
                        "choices": [
                            {
                                "index": 0,
                                "message": {"role": "assistant", "content": reply},
                                "finish_reason": "stop",
                            }
                        ],
                        "usage": CHAT_USAGE,
                    },
                )
        elif path.endswith("/messages") and self.server.anthropic is not None:
            service = self.server.anthropic
            no = service.refuse(self.headers, req)
            if no is not None:
                status, kind, message = no
                self._json(status, {"type": "error", "error": {"type": kind, "message": message}})
            else:
                self._send(200, service.answer(req, reply), "text/event-stream")
        elif path.endswith("/messages"):
            self._send(200, _anthropic_stream({"type": "text", "text": reply}, self.server.usage, 7),
                       "text/event-stream")
        elif path.endswith("/responses"):
            self._send(200, _responses_stream(reply), "text/event-stream")
        else:
            self._json(404, {"error": {"message": "unknown path"}})


class Server(ThreadingHTTPServer):
    daemon_threads = True
    allow_reuse_address = True


def serve(port=0, reply="Nothing to change.", anthropic=None):
    server = Server(("127.0.0.1", port), Handler)
    server.reply = reply
    server.last = None
    server.anthropic = anthropic
    # The fixed usage of `/v1/messages`, for a test to change.
    server.usage = dict(FIXED_ANTHROPIC_USAGE)
    thread = threading.Thread(target=server.serve_forever, kwargs={"poll_interval": 0.02}, daemon=True)
    thread.start()
    return server, thread


def main():
    parser = argparse.ArgumentParser(description="Fake model API for offline kit tests.")
    parser.add_argument("--reply", default="Nothing to change.")
    args = parser.parse_args()
    server, _thread = serve(0, args.reply)
    print(json.dumps({"port": server.server_address[1]}), flush=True)
    done = threading.Event()
    signal.signal(signal.SIGTERM, lambda *_: done.set())
    signal.signal(signal.SIGINT, lambda *_: done.set())
    done.wait()
    threading.Thread(target=server.shutdown).start()
    return 0


if __name__ == "__main__":
    sys.exit(main())
