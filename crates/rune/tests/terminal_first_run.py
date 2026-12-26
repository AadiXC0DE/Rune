"""Start banner tips and /init through the real binary in a PTY."""

import fcntl
import http.server
import json
import os
import pathlib
import pty
import select
import socket
import struct
import subprocess
import sys
import tempfile
import termios
import threading
import time


prompts = []
errors = []
scenario = sys.argv[2]
assert scenario in {"tips", "init", "first", "leave", "ready", "again", "unlisted", "nothing"}, scenario
authorizations = []
tunnels = []


def chunk(delta, finish=None):
    return ("data: " + json.dumps({"choices": [{
        "index": 0, "delta": delta, "finish_reason": finish,
    }]}) + "\n\n").encode()


class Provider(http.server.BaseHTTPRequestHandler):
    def log_message(self, *_args):
        pass

    def do_CONNECT(self):
        # Stands in for a proxy, so a request to a real provider ends here.
        tunnels.append(self.path)
        self.send_error(403)

    def do_GET(self):
        authorizations.append(self.headers.get("Authorization"))
        if scenario in {"unlisted", "nothing"}:
            self.send_error(403)
            return
        # Two models, so there is something to choose.
        body = json.dumps({"data": [{"id": "first-fixture"}, {"id": "second-fixture"}]}).encode()
        self.send_response(200)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)

    def do_POST(self):
        try:
            request = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
            messages = request["messages"]
            prompts.append(messages[-1]["content"])
            body = chunk({"content": "INIT-ANSWERED"}) + chunk({}, "stop") + b"data: [DONE]\n\n"
            self.send_response(200)
            self.send_header("Content-Type", "text/event-stream")
            self.send_header("Content-Length", str(len(body)))
            self.end_headers()
            self.wfile.write(body)
        except (BrokenPipeError, ConnectionResetError):
            pass
        except Exception as error:
            errors.append(repr(error))


def controlling_terminal():
    os.setsid()
    fcntl.ioctl(0, termios.TIOCSCTTY, 0)


with tempfile.TemporaryDirectory(prefix="rune-first-run-") as directory:
    root = pathlib.Path(directory)
    workspace = root / "work"
    workspace.mkdir()
    config = root / "config" / "rune"
    config.mkdir(parents=True, mode=0o700)
    config_file = config / "config.toml"
    config_file.write_text("auto_upgrade = false\n")
    config_file.chmod(0o600)
    server = http.server.ThreadingHTTPServer(("127.0.0.1", 0), Provider)
    server.daemon_threads = True
    server_thread = threading.Thread(target=server.serve_forever, daemon=True)
    server_thread.start()
    environment = child_environment({
        key: value for key, value in os.environ.items()
        if not key.startswith("RUNE_") and key.lower() not in {
            "http_proxy", "https_proxy", "all_proxy",
        }
    })
    environment.update({
        "HOME": directory,
        "XDG_CONFIG_HOME": str(root / "config"),
        "XDG_DATA_HOME": str(root / "data"),
        "XDG_STATE_HOME": str(root / "xdg-state"),
        "RUNE_HOME": str(root / "state"),
        "RUNE_PROVIDER": "chat_completions",
        "RUNE_BASE_URL": f"http://127.0.0.1:{server.server_port}/v1",
        "RUNE_MODEL": "first-fixture",
        "RUNE_API_KEY_ENV": "RUNE_FIRST_TEST_KEY",
        "RUNE_FIRST_TEST_KEY": "fixture-key",
        "NO_COLOR": "1",
        "TERM": "xterm-256color",
    })
    if scenario in {"first", "leave", "ready", "again"}:
        # Nothing is configured: the first start connects.
        for key in ["RUNE_PROVIDER", "RUNE_BASE_URL", "RUNE_MODEL", "RUNE_API_KEY_ENV"]:
            environment.pop(key)
        for key in [key for key in environment if key.endswith("_API_KEY")]:
            environment.pop(key)
    if scenario in {"unlisted", "nothing"}:
        # A connection saved without a model, to an endpoint that lists none.
        environment.pop("RUNE_MODEL")
    if scenario == "unlisted":
        environment["RUNE_PROVIDER"] = "anthropic"
        environment["RUNE_BASE_URL"] = f"http://127.0.0.1:{server.server_port}"
    if scenario == "ready":
        environment["ANTHROPIC_API_KEY"] = "fixture-key"
        environment["HTTPS_PROXY"] = f"http://127.0.0.1:{server.server_port}"

    def start():
        master, slave = pty.openpty()
        fcntl.ioctl(slave, termios.TIOCSWINSZ, struct.pack("HHHH", 24, 100, 0, 0))
        try:
            child = subprocess.Popen(
                [sys.argv[1]], stdin=slave, stdout=slave, stderr=slave,
                cwd=workspace, env=environment, preexec_fn=controlling_terminal,
            )
        finally:
            os.close(slave)
        return child, master, bytearray()

    def wait_for(child, master, transcript, text, start=0):
        deadline = time.monotonic() + 15
        while text.encode() not in transcript[start:]:
            assert time.monotonic() < deadline, (
                f"timed out waiting for {text!r}:\n" + transcript.decode(errors="replace")
            )
            assert child.poll() is None, "Rune exited before the expected frame"
            if select.select([master], [], [], 0.05)[0]:
                transcript.extend(os.read(master, 65536))
        assert not errors, errors

    def quit(child, master, transcript):
        os.write(master, b"/quit\r")
        assert drain_wait(child, master, 15, transcript) == 0
        os.close(master)

    def walk(child, master, transcript, target):
        """Moves down the card until the row that starts with target is highlighted."""
        begin = len(transcript)
        for _ in range(40):
            if f"> {target}".encode() in transcript[begin:]:
                return
            mark = len(transcript)
            os.write(master, b"\x1b[B")
            wait_for(child, master, transcript, "\x1b[?25h", mark)
        raise AssertionError(f"never reached {target}:\n" + transcript.decode(errors="replace"))

    def choose_own_service(child, master, transcript, port):
        """Chooses the row for a service of one's own and gives its address and key."""
        wait_for(child, master, transcript, "connect a model to start")
        walk(child, master, transcript, "more")
        begin = len(transcript)
        os.write(master, b"\r")
        # The mark stands on it when the longer list opens.
        wait_for(child, master, transcript, "> your own server", begin)
        os.write(master, b"\r")
        wait_for(child, master, transcript, "address of the server, as in https://host/v1")
        url = f"http://127.0.0.1:{port}/v1"
        os.write(master, url.encode())
        wait_for(child, master, transcript, url)
        os.write(master, b"\r")
        wait_for(child, master, transcript, "API key for your own server")
        begin = len(transcript)
        os.write(master, b"fixture-key")
        wait_for(child, master, transcript, "(hidden, 11 characters)", begin)
        begin = len(transcript)
        os.write(master, b"\r")
        return begin

    if scenario == "first":
        child, master, transcript = start()
        try:
            wait_for(child, master, transcript, "session ")
            begin = choose_own_service(child, master, transcript, server.server_port)
            wait_for(child, master, transcript, "name for this server", begin)
            wait_for(child, master, transcript, "> local", begin)
            os.write(master, b"\r")
            wait_for(child, master, transcript, "choose a model from local", begin)
            assert b"fixture-key" not in transcript, "the key was drawn"
            os.write(master, b"\r")
            wait_for(child, master, transcript, "this session uses first-fixture", begin)
            assert authorizations and authorizations[-1] == "Bearer fixture-key", authorizations
            begin = len(transcript)
            os.write(master, b"/status\r")
            wait_for(child, master, transcript, "first-fixture", begin)
            quit(child, master, transcript)
        finally:
            if child.poll() is None:
                child.kill()
                drain_wait(child, master, 10, bytearray())
    elif scenario == "ready":
        child, master, transcript = start()
        try:
            wait_for(child, master, transcript, "> anthropic    ANTHROPIC_API_KEY is set")
            assert tunnels == [], tunnels
            os.write(master, b"\r")
            # Nobody answered, so it is saved only when the user says so.
            wait_for(child, master, transcript, "ctrl-s save without checking")
            assert "anthropic" not in config_file.read_text()
            os.write(master, bytes([0x13]))
            wait_for(child, master, transcript, "saved anthropic without checking it; this session uses claude-sonnet-5-6")
            wait_for(child, master, transcript, "/ commands")
            assert tunnels and tunnels[0] == "api.anthropic.com:443", tunnels
            assert b"models from anthropic" not in transcript, "a model picker opened"
            assert 'anthropic = "claude-sonnet-5-6"' in config_file.read_text()
            quit(child, master, transcript)
        finally:
            if child.poll() is None:
                child.kill()
                drain_wait(child, master, 10, bytearray())
    elif scenario in {"unlisted", "nothing"}:
        child, master, transcript = start()
        try:
            if scenario == "unlisted":
                wait_for(child, master, transcript, "could not list models")
                wait_for(child, master, transcript, "starting on claude-sonnet-5-6, its default")
            else:
                wait_for(child, master, transcript, "none are known from before")
                wait_for(child, master, transcript, "type a model id")
                time.sleep(0.2)
                os.write(master, b"my-model")
                wait_for(child, master, transcript, "> use my-model (not listed)")
                time.sleep(0.2)
                os.write(master, b"\r")
                wait_for(child, master, transcript, "> no model my-model is listed")
                os.write(master, b"\r")
                wait_for(child, master, transcript, "model set to my-model")
            wait_for(child, master, transcript, "/ commands")
            quit(child, master, transcript)
        finally:
            if child.poll() is None:
                child.kill()
                drain_wait(child, master, 10, bytearray())
    elif scenario == "again":
        # A server that is not running leads back to its address, with the reason.
        closed = socket.create_server(("127.0.0.1", 0))
        port = closed.getsockname()[1]
        closed.close()
        child, master, transcript = start()
        before = config_file.read_text()
        try:
            begin = choose_own_service(child, master, transcript, port)
            wait_for(child, master, transcript, "nothing is listening at", begin)
            wait_for(child, master, transcript, "enter try again   ctrl-s save without checking", begin)
            begin = len(transcript)
            os.write(master, bytes([0x1b]))
            wait_for(child, master, transcript, "up/down choose   enter connect", begin)
            begin = len(transcript)
            os.write(master, b"\x1b")
            wait_for(child, master, transcript, "\x1b[?25h", begin)
            quit(child, master, transcript)
            assert config_file.read_text() == before, "a failed connection was saved"
            assert not (root / "state" / "credentials.json").exists()
        finally:
            if child.poll() is None:
                child.kill()
                drain_wait(child, master, 10, bytearray())
    elif scenario == "leave":
        child, master, transcript = start()
        before = config_file.read_text()
        try:
            wait_for(child, master, transcript, "esc not now")
            begin = len(transcript)
            os.write(master, b"\x1b")
            wait_for(child, master, transcript, "\x1b[?25h", begin)
            # The session is still there, and leaves only when it is told to.
            begin = len(transcript)
            os.write(master, b"/status\r")
            wait_for(child, master, transcript, "permissions", begin)
            quit(child, master, transcript)
            assert config_file.read_text() == before, "esc changed the configuration"
            assert not (root / "state" / "credentials.json").exists()
        finally:
            if child.poll() is None:
                child.kill()
                drain_wait(child, master, 10, bytearray())
    elif scenario == "tips":
        tips = []
        for _ in range(2):
            child, master, transcript = start()
            try:
                wait_for(child, master, transcript, "/ commands")
                assert b"rune " in transcript and b" auto " in transcript, transcript
                text = transcript.decode(errors="replace")
                line = next(row for row in text.replace("\r", "\n").split("\n") if "tip: " in row)
                tips.append(line[line.index("tip: "):])
                quit(child, master, transcript)
            finally:
                if child.poll() is None:
                    child.kill()
                    drain_wait(child, master, 10, bytearray())
        assert tips[0] != tips[1], tips
    else:
        child, master, transcript = start()
        try:
            wait_for(child, master, transcript, "/ commands")
            begin = len(transcript)
            os.write(master, b"/init\r")
            wait_for(child, master, transcript, "INIT-ANSWERED", begin)
            assert prompts, prompts
            assert prompts[-1].startswith(
                "Write an AGENTS.md file at the repository root for coding agents working here."
            ), prompts[-1]
            # The echo is the command, not the whole prompt.
            assert b"\xe2\x96\x8c /init" in transcript[begin:], transcript[begin:]
            quit(child, master, transcript)
        finally:
            if child.poll() is None:
                child.kill()
                drain_wait(child, master, 10, bytearray())
    server.shutdown()
    server.server_close()
    server_thread.join(timeout=10)
