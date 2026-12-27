"""A refused request: the model list opens, and only a yes sends it again."""

import fcntl
import http.server
import json
import os
import pathlib
import pty
import select
import struct
import subprocess
import sys
import tempfile
import termios
import threading
import time

requests = []


class Provider(http.server.BaseHTTPRequestHandler):
    def log_message(self, *_args):
        pass

    def answer(self, status, kind, body):
        self.send_response(status)
        self.send_header("Content-Type", kind)
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)

    def do_GET(self):
        models = [{"id": "careful"}, {"id": "open-minded"}]
        self.answer(200, "application/json", json.dumps({"data": models}).encode())

    def do_POST(self):
        request = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
        requests.append(request)
        if request["model"] == "careful":
            error = {"code": "content_policy_violation", "message": "Not this."}
            self.answer(400, "application/json", json.dumps({"error": error}).encode())
            return
        frames = [{"index": 0, "delta": {"content": "Of course."}},
                  {"index": 0, "delta": {}, "finish_reason": "stop"}]
        body = "".join("data: " + json.dumps({"choices": [frame]}) + "\n\n" for frame in frames)
        self.answer(200, "text/event-stream", (body + "data: [DONE]\n\n").encode())


def controlling_terminal():
    os.setsid()
    fcntl.ioctl(0, termios.TIOCSCTTY, 0)


with tempfile.TemporaryDirectory(prefix="rune-refusal-") as directory:
    root = pathlib.Path(directory)
    workspace = root / "work"
    workspace.mkdir()
    config = root / "config" / "rune"
    config.mkdir(parents=True, mode=0o700)
    (config / "config.toml").write_text("auto_upgrade = false\n")
    (config / "config.toml").chmod(0o600)
    server = http.server.ThreadingHTTPServer(("127.0.0.1", 0), Provider)
    server.daemon_threads = True
    threading.Thread(target=server.serve_forever, daemon=True).start()
    environment = child_environment({
        "PATH": os.environ["PATH"],
        "HOME": directory,
        "XDG_CONFIG_HOME": str(root / "config"),
        "XDG_DATA_HOME": str(root / "data"),
        "RUNE_HOME": str(root / "state"),
        "RUNE_PROVIDER": "chat_completions",
        "RUNE_BASE_URL": f"http://127.0.0.1:{server.server_port}/v1",
        "RUNE_MODEL": "careful",
        "RUNE_API_KEY_ENV": "RUNE_REFUSAL_KEY",
        "RUNE_REFUSAL_KEY": "fixture-key",
        "NO_COLOR": "1",
        "TERM": "xterm-256color",
    })
    master, slave = pty.openpty()
    fcntl.ioctl(slave, termios.TIOCSWINSZ, struct.pack("HHHH", 30, 100, 0, 0))
    child = subprocess.Popen(
        [sys.argv[1]], stdin=slave, stdout=slave, stderr=slave, cwd=workspace,
        env=environment, preexec_fn=controlling_terminal,
    )
    os.close(slave)
    seen = bytearray()

    def wait_for(text, start=0):
        deadline = time.monotonic() + 30
        while text.encode() not in seen[start:]:
            assert time.monotonic() < deadline, (text, seen.decode(errors="replace"))
            assert child.poll() is None, seen.decode(errors="replace")
            if select.select([master], [], [], 0.05)[0]:
                seen.extend(os.read(master, 65536))

    try:
        wait_for("/ commands")
        os.write(master, b"sharpen it")
        wait_for("> sharpen it")
        os.write(master, b"\r")
        wait_for("the provider refused this request on policy grounds")
        listed = len(seen)
        wait_for("open-minded", listed - 4096 if listed > 4096 else 0)
        os.write(master, b"open-m")
        wait_for("> open-m", listed)
        os.write(master, b"\r")
        wait_for("send the same message to open-minded?")
        assert [request["model"] for request in requests] == ["careful"], requests
        time.sleep(1.0)  # A question takes no key that was typed for something else.
        os.write(master, b"y")
        wait_for("Of course.")
        assert idle_wait(master, 30, seen)
        first, second = requests
        assert second.pop("model") == "open-minded" and first.pop("model") == "careful"
        assert first == second, (first, second)
        os.write(master, b"/quit\r")
        assert drain_wait(child, master, 30, seen) == 0
    finally:
        if child.poll() is None:
            child.kill()
            drain_wait(child, master, 10, bytearray())
