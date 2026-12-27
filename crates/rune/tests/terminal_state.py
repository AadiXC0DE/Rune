"""What a session is doing, as the terminal and Herdr are told, in a real PTY."""

import base64
import fcntl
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

BINARY, SCENARIO = sys.argv[1:3]
QUESTION = b"\x1b]7501;?\x1b\\"
LAST_QUERY = b"\x1b[c"
ANSWER = b"\x1b]7501;?:states=idle,working,done,blocked,error:kinds=permission,question,auth\x1b\\"
ATTRIBUTES = b"\x1b[?62;22c"
held = threading.Event()
reset = threading.Event()


def chunk(delta, finish=None):
    return ("data: " + json.dumps({"choices": [{
        "index": 0, "delta": delta, "finish_reason": finish,
    }]}) + "\n\n").encode()


def call(name, arguments):
    return chunk({"tool_calls": [{
        "index": 0, "id": "call", "type": "function",
        "function": {"name": name, "arguments": json.dumps(arguments)},
    }]}) + chunk({}, "tool_calls") + b"data: [DONE]\n\n"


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
        self.answer(200, "application/json", json.dumps({"data": [{"id": "fixture"}]}).encode())

    def do_POST(self):
        request = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
        last = request["messages"][-1]
        text = last["content"] if last["role"] == "user" else ""
        body = chunk({"content": "ANSWERED"}) + chunk({}, "stop") + b"data: [DONE]\n\n"
        if text.startswith("limit") and not reset.is_set():
            self.answer(429, "application/json", json.dumps({"error": {
                "type": "usage_limit_reached", "message": "USED UP", "resets_in_seconds": 7200,
            }}).encode())
            return
        if text.startswith("fail"):
            self.answer(400, "application/json", b'{"error": {"message": "NOT LIKE THIS"}}')
            return
        if text.startswith("run"):
            body = call("shell", {"command": "touch made"})
        elif text.startswith("ask"):
            body = call("ask_user_question", {"questions": [{
                "question": "Which one?",
                "options": [
                    {"label": "Alpha", "description": "The first"},
                    {"label": "Beta", "description": "The second"},
                ],
            }]})
        elif text.startswith("hold"):
            held.set()
            time.sleep(30)
        try:
            self.answer(200, "text/event-stream", body)
        except (BrokenPipeError, ConnectionResetError):
            pass


def controlling_terminal():
    os.setsid()
    fcntl.ioctl(0, termios.TIOCSCTTY, 0)


class Session:
    """The binary in a terminal of its own, which may know the protocol."""

    def __init__(self, environment, directory, knows=True, arguments=()):
        self.master, slave = pty.openpty()
        fcntl.ioctl(slave, termios.TIOCSWINSZ, struct.pack("HHHH", 30, 100, 0, 0))
        self.child = subprocess.Popen(
            [BINARY, *arguments], stdin=slave, stdout=slave, stderr=slave, cwd=directory,
            env=environment, preexec_fn=controlling_terminal,
        )
        os.close(slave)
        self.seen = bytearray()
        self.knows = knows

    def open(self):
        self.wait_for(LAST_QUERY)
        os.write(self.master, (ANSWER if self.knows else b"") + ATTRIBUTES)
        self.wait_for(b"/ commands")

    def read(self):
        if select.select([self.master], [], [], 0.05)[0]:
            try:
                self.seen.extend(os.read(self.master, 65536))
            except OSError:
                time.sleep(0.01)

    def until(self, reached, what):
        deadline = time.monotonic() + 30
        while not reached():
            assert time.monotonic() < deadline, (what, self.seen.decode(errors="replace"))
            self.read()

    def wait_for(self, text, start=0):
        self.until(lambda: text in self.seen[start:], text)

    def states(self):
        """Every report so far, without the marks around it."""
        return [found.decode() for found in
                re.findall(rb"\x1b\]7501;(state=[^\x1b\x07]*)\x1b\\", bytes(self.seen))]

    def says(self, *states):
        """Waits until these are the reports since the last look, no more and no less."""
        wanted = [f"{state}:app=rune" if state != "state=clear" else state for state in states]
        self.until(lambda: len(self.states()) >= self.looked + len(wanted), wanted)
        assert self.states()[self.looked:] == wanted, (
            self.states(), self.seen[-3000:].decode(errors="replace"))
        self.looked += len(wanted)

    looked = 0

    def send(self, line):
        assert idle_wait(self.master, 30, self.seen)
        os.write(self.master, line.encode() + b"\r")

    def ends(self):
        return drain_wait(self.child, self.master, 30, self.seen)


def every_state(session, root):
    session.says("state=idle")
    session.send("hello")
    session.says("state=working", "state=done")
    session.send("run it")
    session.says("state=working", "state=blocked:kind=permission")
    time.sleep(0.5)  # An approval takes no key that was typed for something else.
    os.write(session.master, b"y")
    session.says("state=working", "state=done")
    session.send("ask me")
    session.says("state=working", "state=blocked:kind=question")
    time.sleep(0.5)
    os.write(session.master, b"\r")
    session.says("state=working", "state=done")
    session.send("fail now")
    session.says("state=working", "state=error")
    session.send("hold on")
    assert held.wait(30)
    session.says("state=working")
    os.write(session.master, b"\x1b")
    # An interrupted program is at rest, not failed.
    session.says("state=idle")

    # The user's editor has the terminal, so nothing is said of Rune meanwhile.
    assert idle_wait(session.master, 30, session.seen)
    os.write(session.master, b"\x07")
    session.says("state=clear")
    before = session.seen.rindex(b"\x1b]7501;state=clear")
    session.until(lambda: (root / "edited").exists(), "the editor")
    assert b"EDITOR HAS IT" in session.seen[before:], session.seen[before:]
    session.says("state=idle")
    assert session.seen.rindex(b"\x1b]7501;state=idle") > session.seen.rindex(b"EDITOR HAS IT")


def herdr_calls(log):
    if not log.exists():
        return []
    return [json.loads(line) for line in log.read_text().splitlines()]


def options(words):
    """The options of one call, and the command after `--`."""
    command = words[words.index("--") + 1:] if "--" in words else None
    named = words[3:words.index("--")] if command else words[3:]
    return dict(zip(named[::2], named[1::2])), command


with tempfile.TemporaryDirectory(prefix="rune-state-", ignore_cleanup_errors=True) as directory:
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
        'auto_upgrade = false\nprovider = "chat_completions"\npermission_mode = "ask"\n'
        + ("terminal_status = false\n" if SCENARIO == "off" else "")
        + f'base_url = "http://127.0.0.1:{server.server_port}/v1"\n'
        '[models.chat_completions]\nid = "fixture"\n'
        # In `ask` a question to the user is approved first, which is not looked at here.
        '[[permission.rules]]\ntool = "ask_user_question"\nmatch = "*"\ndecision = "allow"\n')
    config_file.chmod(0o600)
    editor = root / "editor"
    editor.write_text(f"#!/bin/sh\nprintf 'EDITOR HAS IT'\n: > {root}/edited\n")
    editor.chmod(0o755)
    log = root / "herdr.log"
    herdr = root / "herdr"
    herdr.write_text(
        f"#!{sys.executable}\nimport json, sys, time\n"
        f"open({str(log)!r}, 'a').write(json.dumps(sys.argv[1:]) + '\\n')\n"
        + ("time.sleep(600)\n" if SCENARIO == "hanging" else ""))
    herdr.chmod(0o755)
    announced = {
        "HERDR_ENV": "1",
        "HERDR_PANE_ID": "w1:p2",
        "HERDR_BIN_PATH": str(herdr),
        "HERDR_SOCKET_PATH": str(root / "herdr.sock"),
    }
    environment = child_environment({
        # Rune is found by its name, as it is where it was installed.
        "PATH": os.path.dirname(BINARY) + os.pathsep + os.environ["PATH"],
        "HOME": directory,
        "XDG_CONFIG_HOME": str(root / "config"),
        "XDG_DATA_HOME": str(root / "data"),
        "XDG_STATE_HOME": str(root / "xdg-state"),
        "OPENAI_API_KEY": "fixture-key",
        "EDITOR": str(editor),
        "NO_COLOR": "1",
        "TERM": "xterm-256color",
    })

    if SCENARIO == "states":
        session = Session(environment, workspace)
        session.open()
        every_state(session, root)
        os.write(session.master, b"\x04")
        assert session.ends() == 0
        session.says("state=clear")
        assert not log.exists(), "Herdr is told only where it announces itself"
    elif SCENARIO == "limit":
        clock = root / "clock"
        environment["RUNE_DEBUG_CLOCK"] = str(clock)
        environment["TZ"] = "UTC"
        session = Session({**environment, **announced}, workspace)
        session.open()
        session.says("state=idle")
        session.send("limit me")
        session.says("state=working", "state=error")
        session.wait_for(b"when the limit of chat_completions resets?")
        time.sleep(1.0)  # A question takes no key that was typed for something else.
        os.write(session.master, b"y")
        session.until(lambda: b":msg=" in session.seen, "the wait")
        # Nobody has to do anything, so it is not blocked; the words say why it stands still.
        _, waits = session.states()[session.looked:]
        found = re.fullmatch(r"state=working:msg=([A-Za-z0-9+/=]+):app=rune", waits)
        said = base64.b64decode(found[1]).decode()
        time_of_day = re.fullmatch(r"waiting for a limit until ((?:\w+ \d+ \w+ )?\d\d:\d\d)", said)
        assert time_of_day, said
        title = f"waiting until {time_of_day[1]}\x1b\\".encode()
        assert title in session.seen, bytes(session.seen[-2000:])
        session.until(lambda: said in json.dumps(herdr_calls(log)), "Herdr is told")
        session.looked = len(session.states())
        # The computer slept past the time: only the wall clock moved.
        reset.set()
        clock.write_text("7300")
        session.says("state=working", "state=done")
        assert b"ANSWERED" in session.seen
        os.write(session.master, b"\x04")
        assert session.ends() == 0
        session.says("state=clear")
    elif SCENARIO in ("signal", "crash"):
        if SCENARIO == "crash":
            environment["RUNE_DEBUG_PANIC_AFTER_FIRST_FRAME"] = "1"
        environment.update(announced)
        session = Session(environment, workspace)
        if SCENARIO == "crash":
            session.wait_for(LAST_QUERY)
            os.write(session.master, ANSWER + ATTRIBUTES)
        else:
            session.open()
            session.send("hold on")
            session.says("state=idle", "state=working")
            session.child.send_signal(signal.SIGTERM)
        assert session.ends() != 0
        assert session.states()[-1] == "state=clear", session.states()
        assert session.states()[-2] == ("state=idle:app=rune" if SCENARIO == "crash"
                                        else "state=working:app=rune"), session.states()
        session.until(lambda: any(words[1] == "release-agent" for words in herdr_calls(log)),
                      "the pane is given back")
    elif SCENARIO in ("silent", "off", "accessible"):
        # `off` also stands for a terminal that knows the protocol.
        if SCENARIO != "silent":
            environment.update(announced)
        accessible = SCENARIO == "accessible"
        session = Session(environment, workspace, knows=SCENARIO == "off",
                          arguments=["--accessible"] if accessible else [])
        if accessible:
            session.wait_for(b"Input:")
            assert QUESTION not in session.seen, bytes(session.seen)
            os.write(session.master, b"hello\n")
        else:
            session.open()
            assert QUESTION in session.seen, bytes(session.seen)
            session.send("hello")
        session.wait_for(b"ANSWERED")
        if accessible:
            os.write(session.master, b"/quit\n")
        else:
            assert idle_wait(session.master, 30, session.seen)
            os.write(session.master, b"\x04")
        assert session.ends() == 0
        assert b"]7501;state" not in session.seen, bytes(session.seen)
        assert not log.exists(), herdr_calls(log)
    elif SCENARIO == "piped":
        environment.update(announced)
        output = subprocess.run([BINARY, "ask", "hello"], cwd=workspace, env=environment,
                                capture_output=True, timeout=60)
        assert output.returncode == 0 and b"ANSWERED" in output.stdout, output
        assert b"7501" not in output.stdout + output.stderr, output
        assert not log.exists(), herdr_calls(log)
    elif SCENARIO == "herdr":
        environment.update(announced)
        # What the terminal is told and what Herdr is told do not depend on each other.
        session = Session(environment, workspace, knows=False, arguments=["--permission-mode", "ask"])
        session.open()

        def told():
            calls = [options(words) + (words[:3],) for words in herdr_calls(log)]
            return [(named.get("--state"), named.get("--message")) for named, _, _ in calls]

        session.until(lambda: told() == [("idle", None)], "idle")
        session.send("run it")
        blocked = ("blocked", "waiting for your approval")
        session.until(lambda: told()[-1] == blocked, "blocked")
        time.sleep(0.5)
        os.write(session.master, b"y")
        session.until(lambda: told()[-1] == ("idle", None), "at rest again")
        # A state that ended before it was told is left out, so only the order is certain.
        assert [state for state, _ in told()].count("blocked") == 1, told()
        os.write(session.master, b"/new\r")
        session.wait_for(b"started session")
        session.until(lambda: len({options(words)[0]["--agent-session-id"]
                                   for words in herdr_calls(log)}) == 2, "the other session")
        assert idle_wait(session.master, 30, session.seen)
        os.write(session.master, b"\x04")
        assert session.ends() == 0
        session.until(lambda: herdr_calls(log)[-1][1] == "release-agent", "the pane is given back")
        calls = herdr_calls(log)
        numbers = []
        for words in calls:
            named, command = options(words)
            assert words[0] == "pane" and words[2] == "w1:p2", words
            assert named["--source"] == named["--agent"] == "rune", words
            numbers.append(int(named["--seq"]))
            if words[1] == "report-agent":
                assert command == ["rune", "--permission-mode", "ask", "--resume",
                                   named["--agent-session-id"]], words
            assert "touch made" not in json.dumps(words), words
        assert numbers == sorted(set(numbers)), numbers
        assert [words[1] for words in calls].count("release-agent") == 1, calls
    elif SCENARIO == "hanging":
        environment.update(announced)
        session = Session(environment, workspace)
        session.open()
        session.until(lambda: herdr_calls(log), "the first call")
        began = time.monotonic()
        session.send("hello")
        session.wait_for(b"ANSWERED")
        assert idle_wait(session.master, 30, session.seen)
        os.write(session.master, b"\x04")
        assert session.ends() == 0
        # Less than the one call that hangs all along would take.
        assert time.monotonic() - began < 30
    elif SCENARIO == "doctor":
        for knows, said in ((True, "answered that it knows OSC 7501"),
                            (False, "it did not answer that it knows it")):
            session = Session({**environment, **announced}, workspace, knows=knows,
                              arguments=["doctor", "--offline"])
            session.wait_for(LAST_QUERY)
            os.write(session.master, (ANSWER if knows else b"") + ATTRIBUTES)
            session.ends()
            # A line is wrapped by nobody here: it ends where Rune ends it.
            state = next(line for line in session.seen.decode(errors="replace").splitlines()
                         if line.startswith("ok      session state"))
            assert said in state and f"Herdr, which named {herdr}" in state, state
            assert "]7501;state" not in session.seen.decode(errors="replace")
    else:
        raise AssertionError(SCENARIO)
