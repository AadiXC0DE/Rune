"""Reports a session's resume command, and runs it as a restarted terminal does."""

import base64
import fcntl
import hashlib
import http.server
import json
import os
import pathlib
import pty
import re
import select
import signal
import struct
import subprocess
import sys
import tempfile
import termios
import threading
import time

TOKEN = "fixture-token-0123456789"
requests = []


def chunk(delta, finish=None):
    return ("data: " + json.dumps({"choices": [{
        "index": 0, "delta": delta, "finish_reason": finish,
    }]}) + "\n\n").encode()


class Provider(http.server.BaseHTTPRequestHandler):
    def log_message(self, *_args):
        pass

    def answer(self, kind, body):
        self.send_response(200)
        self.send_header("Content-Type", kind)
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)

    def do_GET(self):
        self.answer("application/json", json.dumps({"data": [{"id": "fixture"}]}).encode())

    def do_POST(self):
        request = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
        requests.append(request)
        self.answer("text/event-stream", chunk({"content": f"A{len(requests)}."})
                    + chunk({}, "stop") + b"data: [DONE]\n\n")


def controlling_terminal():
    os.setsid()
    fcntl.ioctl(0, termios.TIOCSCTTY, 0)


class Session:
    """The binary in a terminal of its own."""

    def __init__(self, arguments, directory, environment):
        self.master, slave = pty.openpty()
        fcntl.ioctl(slave, termios.TIOCSWINSZ, struct.pack("HHHH", 30, 100, 0, 0))
        self.child = subprocess.Popen(
            arguments, stdin=slave, stdout=slave, stderr=slave, cwd=directory,
            env=environment, preexec_fn=controlling_terminal,
        )
        os.close(slave)
        self.seen = bytearray()
        self.wait_for(b"/ commands")

    def wait_for(self, text, start=0):
        deadline = time.monotonic() + 30
        while text not in self.seen[start:]:
            assert time.monotonic() < deadline, (text, self.seen.decode(errors="replace"))
            assert self.child.poll() is None, self.seen.decode(errors="replace")
            if select.select([self.master], [], [], 0.05)[0]:
                self.seen.extend(os.read(self.master, 65536))

    def send(self, line, reply):
        start = len(self.seen)
        os.write(self.master, line.encode() + b"\r")
        self.wait_for(reply.encode(), start)
        assert idle_wait(self.master, 30, self.seen)

    def reports(self):
        """The reports so far, each checked against the token as a terminal does."""
        found = []
        for body, mac in re.findall(rb"\x1b\]7577;([^\x1b\x07]*):mac=([0-9a-f]{64})\x1b\\",
                                    bytes(self.seen)):
            assert hashlib.sha256(body + b":" + TOKEN.encode()).hexdigest().encode() == mac
            keys = dict(pair.split("=", 1) for pair in body.decode().split(":"))
            assert int(keys["pid"]) == self.child.pid
            assert abs(int(keys["time"]) - time.time()) < 60
            if "argv" in keys:
                keys["argv"] = [base64.b64decode(word).decode()
                                for word in keys["argv"].split(",")]
                keys["cwd"] = base64.b64decode(keys["cwd"]).decode()
            found.append(keys)
        assert self.seen.count(b"\x1b]7577;") == len(found), bytes(self.seen)
        assert TOKEN.encode() not in self.seen
        return found

    def leave(self):
        os.write(self.master, b"/quit\r")
        assert drain_wait(self.child, self.master, 30, self.seen) == 0


with tempfile.TemporaryDirectory(prefix="rune-program-resume-") as directory:
    root = pathlib.Path(directory).resolve()
    workspace = root / "work"
    workspace.mkdir()
    config = root / "config" / "rune"
    config.mkdir(parents=True, mode=0o700)
    server = http.server.ThreadingHTTPServer(("127.0.0.1", 0), Provider)
    server.daemon_threads = True
    threading.Thread(target=server.serve_forever, daemon=True).start()
    config_file = config / "config.toml"
    config_file.write_text(
        'auto_upgrade = false\nprovider = "chat_completions"\n'
        f'base_url = "http://127.0.0.1:{server.server_port}/v1"\n'
        '[models.chat_completions]\nid = "fixture"\n')
    config_file.chmod(0o600)
    environment = child_environment({
        "PATH": os.environ["PATH"],
        "HOME": directory,
        "XDG_CONFIG_HOME": str(root / "config"),
        "XDG_DATA_HOME": str(root / "data"),
        "XDG_STATE_HOME": str(root / "xdg-state"),
        "OPENAI_API_KEY": "fixture-key",
        "NO_COLOR": "1",
        "TERM": "xterm-256color",
        "OSC7577_TOKEN": TOKEN,
    })
    binary = sys.argv[1]

    session = Session([binary, "--permission-mode", "ask"], workspace, environment)
    session.send("one", "A1.")
    first = session.reports()
    assert len(first) == 1, first
    # The options it was started with come back, and the folder.
    assert first[0]["argv"][:-1] == [binary, "--permission-mode", "ask", "--resume"], first
    assert first[0]["cwd"] == str(workspace), first

    # Another conversation is another command.
    os.write(session.master, b"/new\r")
    session.wait_for(b"started session")
    deadline = time.monotonic() + 30
    while len(session.reports()) < 2:
        assert time.monotonic() < deadline
        if select.select([session.master], [], [], 0.05)[0]:
            session.seen.extend(os.read(session.master, 65536))
    session.send("two", "A2.")
    argv = session.reports()[-1]["argv"]
    assert argv[-1] != first[0]["argv"][-1], argv

    # The terminal goes away: the report stands.
    session.child.send_signal(signal.SIGHUP)
    drain_wait(session.child, session.master, 30, session.seen)
    assert all("clear" not in report for report in session.reports())

    # It starts again and runs the command.
    session = Session(argv, workspace, environment)
    session.send("three", "A3.")
    said = [message.get("content") for message in requests[-1]["messages"]
            if message["role"] == "user"]
    assert said == ["two", "three"], said
    assert session.reports()[0]["argv"] == argv
    session.leave()
    assert session.reports()[-1]["clear"] == "1", session.reports()

    # A setting given for this run alone would not come back with it.
    for changed in ({"OSC7577_TOKEN": "short"}, {"RUNE_OFFLINE": "1"}):
        session = Session([binary], workspace, {**environment, **changed})
        session.leave()
        assert b"]7577;" not in session.seen, changed
    del environment["OSC7577_TOKEN"]
    session = Session([binary], workspace, environment)
    session.leave()
    assert b"]7577;" not in session.seen
