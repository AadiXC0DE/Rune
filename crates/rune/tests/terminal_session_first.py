"""A session before its first provider, and one model list over two providers."""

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


scenario = sys.argv[2]
QUESTION = "what does this do?"
GOOD_KEY = "fixture-key"
# Of the shape of a real key, built here so that none stands in this file.
ANTHROPIC_SHAPED = "sk-ant-api03-" + "k3Vx9Qm2Tz7Lp4Wb8Rn5" * 3
UNKNOWN_SHAPED = "sk-" + "k3Vx9Qm2Tz7Lp4Wb8Rn5" * 2
errors = []
captures = []


def chunk(delta, finish=None):
    return ("data: " + json.dumps({"choices": [{
        "index": 0, "delta": delta, "finish_reason": finish,
    }]}) + "\n\n").encode()


def message_stream(blocks, stop):
    """A reply in the Messages format, one complete block at a time."""
    events = [{"type": "message_start", "message": {
        "id": "msg", "role": "assistant", "content": [], "model": "m",
        "usage": {"input_tokens": 10, "output_tokens": 1}}}]
    for index, (start, deltas) in enumerate(blocks):
        events.append({"type": "content_block_start", "index": index, "content_block": start})
        events += [{"type": "content_block_delta", "index": index, "delta": delta}
                   for delta in deltas]
        events.append({"type": "content_block_stop", "index": index})
    events.append({"type": "message_delta", "delta": {"stop_reason": stop},
                   "usage": {"output_tokens": 5}})
    events.append({"type": "message_stop"})
    return b"".join(
        f"event: {event['type']}\ndata: {json.dumps(event)}\n\n".encode() for event in events)


class Server:
    """One scripted provider: what it lists, and every request it was sent."""

    def __init__(self, models, answer):
        self.models = models
        self.answer = answer
        self.listings = []
        self.requests = []
        self.keys = []
        self.status = 200
        self.release = None
        outer = self

        class Handler(http.server.BaseHTTPRequestHandler):
            def log_message(self, *_args):
                pass

            def do_GET(self):
                outer.listings.append(self.headers.get("Authorization"))
                if outer.release is not None:
                    outer.release.wait(20)
                refused = "wrong" in self.headers.get("Authorization", "")
                status = 401 if refused else outer.status
                body = json.dumps({"data": outer.models} if status == 200 else {}).encode()
                try:
                    self.send_response(status)
                    self.send_header("Content-Type", "application/json")
                    self.send_header("Content-Length", str(len(body)))
                    self.end_headers()
                    self.wfile.write(body)
                except (BrokenPipeError, ConnectionResetError):
                    pass

            def do_POST(self):
                try:
                    request = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
                    if "wrong" in self.headers.get("Authorization", ""):
                        self.send_response(401)
                        self.send_header("Content-Length", "0")
                        self.end_headers()
                        return
                    outer.requests.append(request)
                    outer.keys.append(self.headers.get("Authorization"))
                    last = request["messages"][-1]
                    if self.path.endswith("/messages"):
                        if "use a tool" in str(last["content"]):
                            body = message_stream([
                                ({"type": "thinking", "thinking": "", "signature": ""}, [
                                    {"type": "thinking_delta", "thinking": "SIGNED-THOUGHT"},
                                    {"type": "signature_delta", "signature": "c2lnbmVk"}]),
                                ({"type": "tool_use", "id": "toolu_1", "name": "glob_files",
                                  "input": {}}, [
                                    {"type": "input_json_delta",
                                     "partial_json": '{"pattern": "*"}'}]),
                            ], "tool_use")
                        else:
                            body = message_stream([
                                ({"type": "text", "text": ""},
                                 [{"type": "text_delta", "text": outer.answer}])], "end_turn")
                    elif last["role"] == "user" and "use a tool" in str(last["content"]):
                        call = {"index": 0, "id": "call_one", "type": "function", "function": {
                            "name": "glob_files", "arguments": '{"pattern": "*"}'}}
                        body = (chunk({"reasoning_content": "PRIVATE-THOUGHT"})
                                + chunk({"tool_calls": [call]}) + chunk({}, "tool_calls"))
                    elif last["role"] == "user" and "leave it running" in str(last["content"]):
                        call = {"index": 0, "id": "call_run", "type": "function", "function": {
                            "name": "shell", "arguments": json.dumps({
                                "action": "run", "command": "sleep 300", "yield_time_ms": 50})}}
                        body = chunk({"tool_calls": [call]}) + chunk({}, "tool_calls")
                    else:
                        body = chunk({"content": outer.answer}) + chunk({}, "stop")
                    if not self.path.endswith("/messages"):
                        body += b"data: [DONE]\n\n"
                    self.send_response(200)
                    self.send_header("Content-Type", "text/event-stream")
                    self.send_header("Content-Length", str(len(body)))
                    self.end_headers()
                    self.wfile.write(body)
                except (BrokenPipeError, ConnectionResetError):
                    pass
                except Exception as error:
                    errors.append(repr(error))

        self.http = http.server.ThreadingHTTPServer(("127.0.0.1", 0), Handler)
        self.http.daemon_threads = True
        threading.Thread(target=self.http.serve_forever, daemon=True).start()
        self.url = f"http://127.0.0.1:{self.http.server_port}/v1"


def controlling_terminal():
    os.setsid()
    fcntl.ioctl(0, termios.TIOCSCTTY, 0)


class Terminal:
    def __init__(self, arguments, workspace, environment, cols=100, rows=30):
        self.cols, self.rows = cols, rows
        self.master, slave = pty.openpty()
        fcntl.ioctl(slave, termios.TIOCSWINSZ, struct.pack("HHHH", rows, cols, 0, 0))
        self.child = subprocess.Popen(
            [sys.argv[1], *arguments], stdin=slave, stdout=slave, stderr=slave,
            cwd=workspace, env=environment, preexec_fn=controlling_terminal,
        )
        os.close(slave)
        self.seen = bytearray()
        # Where the output of the last key begins.
        self.mark = 0

    def text(self, start=0):
        return self.seen[start:].decode(errors="replace")

    def read(self, wait):
        if select.select([self.master], [], [], wait)[0]:
            self.seen.extend(os.read(self.master, 65536))
            return True
        return False

    def until(self, what, done):
        deadline = time.monotonic() + 20
        while not done():
            assert time.monotonic() < deadline, f"timed out waiting for {what}:\n" + self.text()
            assert self.child.poll() is None, f"Rune ended before {what}:\n" + self.text()
            assert not errors, errors
            self.read(0.05)

    def expect(self, *wanted, start=None):
        start = self.mark if start is None else start
        for text in wanted:
            self.until(repr(text), lambda: text.encode() in self.seen[start:])

    def send(self, keys):
        self.mark = len(self.seen)
        os.write(self.master, keys if isinstance(keys, bytes) else keys.encode())

    def type(self, text):
        """Types text and waits until it is drawn."""
        self.send(text)
        self.expect(text)

    def enter(self):
        self.send(b"\r")

    def step(self, key):
        """Presses a key that redraws, and waits for that frame."""
        self.send(key)
        self.expect("\x1b[?25h")

    def walk(self, target):
        """Moves down until the row that starts with target is highlighted."""
        for _ in range(40):
            if f"> {target}" in self.text(self.mark):
                return
            self.step(b"\x1b[B")
        raise AssertionError(f"never reached {target}:\n" + self.text())

    def capture(self, stage):
        """Keeps the screen once the terminal has been quiet for a moment."""
        deadline = time.monotonic() + 20
        while self.read(0.2):
            assert time.monotonic() < deadline, "the terminal never settled"
        captures.append([stage, self.cols, self.rows, list(self.seen)])

    def resize(self, cols, rows, *wanted):
        """Changes the size; what follows is drawn for the new one."""
        self.mark = len(self.seen)
        self.cols, self.rows = cols, rows
        fcntl.ioctl(self.master, termios.TIOCSWINSZ, struct.pack("HHHH", rows, cols, 0, 0))
        os.killpg(self.child.pid, signal.SIGWINCH)
        self.expect(*wanted)

    def quit(self):
        self.send(b"/quit\r")
        assert drain_wait(self.child, self.master, 20, self.seen) == 0, self.text()
        os.close(self.master)

    def stop(self):
        if self.child.poll() is None:
            self.child.kill()
            drain_wait(self.child, self.master, 10, bytearray())


def model(name, window=None):
    return {"id": name, **({"context_length": window} if window else {})}


with tempfile.TemporaryDirectory(prefix="rune-session-first-") as directory:
    root = pathlib.Path(directory)
    workspace = root / "work"
    workspace.mkdir()
    config = root / "config" / "rune"
    config.mkdir(parents=True, mode=0o700)
    config_file = config / "config.toml"
    config_file.write_text("auto_upgrade = false\nmodel_catalog = false\n")
    config_file.chmod(0o600)
    credentials = root / "state" / "credentials.json"
    base = child_environment({
        key: value for key, value in os.environ.items()
        if not key.startswith("RUNE_") and not key.endswith("_API_KEY")
        and key.lower() not in {"http_proxy", "https_proxy", "all_proxy"}
    })
    base.update({
        "HOME": directory,
        "XDG_CONFIG_HOME": str(root / "config"),
        "XDG_DATA_HOME": str(root / "data"),
        "XDG_STATE_HOME": str(root / "xdg-state"),
        "RUNE_HOME": str(root / "state"),
        "NO_COLOR": "1",
        "TERM": "xterm-256color",
    })
    alpha = Server([model("alpha-1", 200000), model("alpha-2")], "ANSWER-ALPHA")
    beta = Server([model("beta-1"), model("beta-2")], "ANSWER-BETA")
    terminal = None

    def start(*arguments, cols=100, rows=30, **extra):
        global terminal
        terminal = Terminal(arguments, workspace, {**base, **extra}, cols, rows)
        return terminal

    def connected(name, url, key):
        """Connects a provider at a scripted address, with a key that is saved."""
        text = f'auto_upgrade = false\nmodel_catalog = false\nprovider = "{name}"\n'
        config_file.write_text(text + f'base_url = "{url}"\n')
        result = subprocess.run(
            [sys.argv[1], "connect", name], cwd=workspace, capture_output=True,
            env=base, input=key + "\n", text=True,
        )
        assert result.returncode == 0, result.stderr

    def holding(text):
        """The files that hold a text."""
        return [path.name for path in root.rglob("*")
                if path.is_file() and text.encode() in path.read_bytes()]

    def connect_with_card(url, key=GOOD_KEY, stranger=None):
        """Walks the card to a service of one's own and connects it."""
        terminal.walk("more")
        terminal.enter()
        terminal.expect("\x1b[?25h")
        terminal.walk("your own server")
        terminal.enter()
        terminal.expect("address of the server")
        terminal.type(url)
        terminal.enter()
        if stranger is not None:
            terminal.expect(f"send the key in OPENAI_API_KEY to {url.split('/')[2]}?")
            assert alpha.listings == [], alpha.listings
            time.sleep(1.0)  # A question takes no key that was typed for something else.
            terminal.send(stranger)
            if stranger == "y":
                return
        terminal.expect("API key for your own server")
        terminal.send(key)
        terminal.expect(f"(hidden, {len(key)} characters)")

    def take_name():
        """Takes the name that is proposed for the server."""
        terminal.expect("name for this server", "> local")
        terminal.enter()

    try:
        if scenario == "question":
            start()
            terminal.expect("rune ", "not connected", "connect a model to start")
            terminal.type(QUESTION)
            terminal.enter()
            terminal.expect("your message is kept")
            terminal.capture("held")
            connect_with_card(alpha.url)
            terminal.capture("key")
            # Nobody was contacted before the provider and its key were given.
            assert alpha.listings == [], alpha.listings
            assert not credentials.exists()
            terminal.enter()
            take_name()
            terminal.expect("choose a model from local", "> alpha-1")
            terminal.enter()
            terminal.expect("connected local", "ANSWER-ALPHA")
            terminal.until("an idle prompt", lambda: idle_wait(terminal.master, 1, terminal.seen))
            sent = [request["messages"][-1]["content"] for request in alpha.requests]
            assert sent == [QUESTION], sent
            assert alpha.keys == [f"Bearer {GOOD_KEY}"], alpha.keys
            assert GOOD_KEY not in terminal.text(), "the key was drawn"
            assert not re.search(r"\x1b\[[0-9;]*(3[0-9]|38|9[0-7])m", terminal.text()), "colour"
            terminal.send(b"/status\r")
            terminal.expect("alpha-1", "local")
            terminal.quit()
            saved = config_file.read_text()
            assert 'local = "alpha-1"' in saved, saved
            # The next start needs nothing.
            start()
            terminal.expect("rune ", "alpha-1")
            assert "not connected" not in terminal.text(), terminal.text()
            terminal.quit()
        elif scenario == "argument":
            # A leading slash of someone else's words is not a command.
            start("/etc/hosts is odd, why?")
            terminal.expect("your message is kept")
            connect_with_card(alpha.url)
            terminal.enter()
            take_name()
            terminal.expect("> alpha-1")
            terminal.enter()
            terminal.expect("ANSWER-ALPHA")
            sent = [request["messages"][-1]["content"] for request in alpha.requests]
            assert sent == ["/etc/hosts is odd, why?"], sent
            terminal.until("an idle prompt", lambda: idle_wait(terminal.master, 1, terminal.seen))
            terminal.quit()
        elif scenario == "escape":
            before = config_file.read_text()
            start()
            terminal.expect("esc not now")
            terminal.step(b"\x1b")
            terminal.capture("first")
            # Commands work without a provider.
            terminal.type("/pin stay small")
            terminal.enter()
            terminal.expect("pinned constraints:")
            terminal.type("keep me")
            terminal.enter()
            terminal.expect("your message is kept", "esc not now")
            terminal.step(b"\x1b")
            terminal.capture("again")
            terminal.step(b"\x03")
            terminal.quit()
            assert config_file.read_text() == before, "esc changed the configuration"
            assert not credentials.exists()
        elif scenario == "narrow":
            start(cols=32, rows=10)
            terminal.expect("> anthropic")
            terminal.walk("openai")
            terminal.capture("small")
            terminal.resize(24, 8, "> openai")
            terminal.capture("smaller")
            terminal.step(b"\x1b")
            terminal.quit()
        elif scenario == "keyless":
            start(RUNE_PROVIDER="deepseek", RUNE_MODEL="some-model")
            terminal.expect("esc not now")
            terminal.capture("card")
            terminal.step(b"\x1b")
            terminal.quit()
        elif scenario == "refused":
            start()
            terminal.expect("esc not now")
            connect_with_card(alpha.url, "wrong-key-1")
            terminal.enter()
            terminal.expect("your own server refused the key")
            assert not credentials.exists(), "a refused key was saved"
            assert "provider" not in config_file.read_text()
            terminal.send(GOOD_KEY)
            terminal.expect(f"(hidden, {len(GOOD_KEY)} characters)")
            terminal.enter()
            take_name()
            terminal.expect("> alpha-1")
            terminal.enter()
            terminal.expect("connected local")
            assert "wrong-key-1" not in credentials.read_text()
            terminal.quit()
        elif scenario == "refused-command":
            start("connect", "chat_completions", "--url", alpha.url)
            terminal.expect("API key: ")
            terminal.send("wrong-key-1\r")
            terminal.expect("chat_completions refused the key", "Paste another key")
            assert not credentials.exists(), "a refused key was saved"
            terminal.send(GOOD_KEY + "\r")
            # The key is not taken for the id of a model.
            terminal.expect("Choose a model", "model: ")
            terminal.send("1\n")
            terminal.expect("connected chat_completions", "model     alpha-1")
            assert drain_wait(terminal.child, terminal.master, 20, terminal.seen) == 0
            assert GOOD_KEY not in config_file.read_text() + terminal.text()
            assert holding("wrong-key-1") == []
        elif scenario == "variable":
            config_file.write_text(
                "auto_upgrade = false\nmodel_catalog = false\nprovider = \"groq\"\n"
                f"base_url = \"{alpha.url}\"\n[models]\ngroq = \"alpha-1\"\n")
            start(GROQ_API_KEY="wrong-key-1")
            terminal.expect("/ commands")
            terminal.type("hello there")
            terminal.enter()
            terminal.expect("groq refused the key in GROQ_API_KEY", "enter gives another one")
            assert idle_wait(terminal.master, 20, terminal.seen), terminal.text()
            time.sleep(0.5)  # An Enter right after the prompt opened may be a held one.
            terminal.enter()
            terminal.expect("groq refused the key in GROQ_API_KEY",
                            "API key for groq, in place of GROQ_API_KEY")
            terminal.send(GOOD_KEY)
            terminal.expect(f"(hidden, {len(GOOD_KEY)} characters)")
            terminal.enter()
            terminal.expect("groq uses this key from now on, not GROQ_API_KEY", "ANSWER-ALPHA")
            terminal.until("an idle prompt", lambda: idle_wait(terminal.master, 1, terminal.seen))
            terminal.quit()
            # The variable is still set, and is not used again.
            asked = subprocess.run(
                [sys.argv[1], "ask", "hello"], cwd=workspace, capture_output=True, text=True,
                env={**base, "GROQ_API_KEY": "wrong-key-1"}, stdin=subprocess.DEVNULL)
            assert asked.returncode == 0, asked.stderr
            assert alpha.keys == [f"Bearer {GOOD_KEY}"] * 2, alpha.keys
        elif scenario == "stranger":
            start(OPENAI_API_KEY="openai-secret")
            terminal.expect("OPENAI_API_KEY is set")
            connect_with_card(alpha.url, stranger="n")
            assert "works too" not in terminal.text(), "a variable was named for it"
            terminal.enter()
            take_name()
            terminal.expect("> alpha-1")
            terminal.enter()
            terminal.expect("connected local")
            terminal.quit()
            assert set(alpha.listings) == {f"Bearer {GOOD_KEY}"}, alpha.listings
            # A yes is for this host, and is kept.
            alpha.listings.clear()
            for path in (credentials, root / "state" / "connections.json"):
                path.unlink()
            config_file.write_text("auto_upgrade = false\nmodel_catalog = false\n")
            start(OPENAI_API_KEY=GOOD_KEY)
            terminal.expect("OPENAI_API_KEY is set")
            connect_with_card(alpha.url, stranger="y")
            take_name()
            terminal.expect("> alpha-1")
            terminal.enter()
            terminal.expect("connected local")
            terminal.quit()
            assert json.loads((root / "state" / "connections.json").read_text())["key_hosts"] == [
                alpha.url.split("/")[2]]
        elif scenario == "early-key":
            start()
            terminal.expect("esc not now")
            # Offered to the one provider that issues such keys, and to no other.
            terminal.send(f"\x1b[200~{ANTHROPIC_SHAPED}\x1b[201~")
            terminal.expect("so it was not sent or kept", "> anthropic    with the key you gave")
            connect_with_card(alpha.url)
            terminal.enter()
            take_name()
            terminal.expect("> alpha-1")
            terminal.enter()
            terminal.expect("connected local")
            terminal.until("an idle prompt", lambda: idle_wait(terminal.master, 1, terminal.seen))
            # Nor does undoing bring it back.
            terminal.send(b"\x1f")
            terminal.quit()
            assert ANTHROPIC_SHAPED[:30] not in terminal.text(), "the key was drawn"
            assert holding(ANTHROPIC_SHAPED[:30]) == []
            assert alpha.requests == [], alpha.requests
        elif scenario == "early-key-lines":
            start("--accessible")
            terminal.expect("provider: ")
            terminal.send(UNKNOWN_SHAPED + "\n")
            terminal.expect("That looks like an API key", "provider: ")
            terminal.send("\n")
            terminal.expect("Input: enter a prompt")
            terminal.send(UNKNOWN_SHAPED + "\n")
            terminal.expect("That looks like an API key", "provider: ")
            terminal.send("chat_completions\n")
            terminal.expect("endpoint: ")
            terminal.send(alpha.url + "\n")
            terminal.expect("API key: ")
            terminal.send(GOOD_KEY + "\r")
            terminal.expect("model: ")
            terminal.send("1\n")
            terminal.expect("connected chat_completions", "Input: enter a prompt")
            terminal.quit()
            assert "message is kept" not in terminal.text(), terminal.text()
            assert holding(UNKNOWN_SHAPED) == []
            assert alpha.requests == [], alpha.requests
        elif scenario == "accessible":
            start("--accessible")
            terminal.expect("session ", "Which provider would you like to connect?", "provider: ")
            assert "\x1b[" not in terminal.text(), "a control sequence was sent"
            terminal.send(QUESTION + "\n")
            terminal.expect("Your message is kept", "provider: ")
            terminal.send("more\n")
            terminal.expect(". chat_completions", "provider: ")
            number = re.search(r"(\d+)\. chat_completions", terminal.text()).group(1)
            terminal.send(number + "\n")
            terminal.expect("endpoint: ")
            terminal.send(alpha.url + "\n")
            terminal.expect("API key: ")
            terminal.send(GOOD_KEY + "\r")
            terminal.expect("Choose a model", "model: ")
            terminal.send("2\n")
            terminal.expect("connected chat_completions", "ANSWER-ALPHA", "Input: enter a prompt")
            assert GOOD_KEY not in terminal.text(), "the key was echoed"
            sent = [request["messages"][-1]["content"] for request in alpha.requests]
            assert sent == [QUESTION], sent
            assert alpha.requests[0]["model"] == "alpha-2"
            terminal.send("/model\n")
            terminal.expect("alpha-2 (current)", "use /model <id>")
            terminal.send("/quit\n")
            assert drain_wait(terminal.child, terminal.master, 20, terminal.seen) == 0
        elif scenario == "accessible-cancel":
            start("--accessible")
            terminal.expect("provider: ")
            terminal.send("/cancel\n")
            terminal.expect("no provider is connected", "Input: enter a prompt")
            # A message brings the questions back and is kept.
            terminal.send("hello there\n")
            terminal.expect("kept until a provider is connected", "provider: ")
            terminal.send("/quit\n")
            assert drain_wait(terminal.child, terminal.master, 20, terminal.seen) == 0
            assert alpha.listings == [] and not credentials.exists()
        elif scenario == "dialects":
            connected("mistral", beta.url, "key-beta")
            connected("anthropic", alpha.url.removesuffix("/v1"), "key-alpha")
            start()
            terminal.expect("rune ", "alpha-1")

            def turn(text, answer):
                terminal.type(text)
                terminal.enter()
                terminal.expect(answer)
                assert idle_wait(terminal.master, 20, terminal.seen), terminal.text()

            turn("use a tool", "ANSWER-ALPHA")
            terminal.type("/model beta-1")
            terminal.enter()
            terminal.expect("model set to beta-1 on mistral")
            turn("now you use a tool", "ANSWER-BETA")
            sent = beta.requests[-1]["messages"]
            assert "SIGNED-THOUGHT" not in json.dumps(sent) and "c2lnbmVk" not in json.dumps(sent)
            calls = [call["id"] for message in sent for call in message.get("tool_calls") or []]
            results = [message["tool_call_id"] for message in sent if message["role"] == "tool"]
            assert len(calls) == 2 and calls == results, sent
            terminal.type("/model alpha-2")
            terminal.enter()
            terminal.expect("model set to alpha-2 on anthropic")
            turn("last question", "ANSWER-ALPHA")
            request = alpha.requests[-1]
            assert request["model"] == "alpha-2"
            blocks = [(message["role"], block) for message in request["messages"]
                      for block in message["content"] if isinstance(block, dict)]
            used = [block["id"] for role, block in blocks if block["type"] == "tool_use"]
            answered = [block["tool_use_id"] for role, block in blocks
                        if block["type"] == "tool_result"]
            assert len(used) == 2 and used == answered, request["messages"]
            assert all(re.fullmatch(r"[a-zA-Z0-9_-]+", name) for name in used), used
            assert "PRIVATE-THOUGHT" not in json.dumps(request["messages"])
            for role, block in blocks:
                if block["type"] == "thinking":
                    assert block["signature"] == "c2lnbmVk", block
            terminal.quit()
        else:
            connected("groq", alpha.url, "key-alpha")
            connected("mistral", beta.url, "key-beta")
            assert alpha.listings == ["Bearer key-alpha"], alpha.listings
            if scenario == "effort":
                # Of the models there only those with a known name take a level.
                with config_file.open("a") as config_text:
                    config_text.write('[providers.mistral.compat]\nthinking_format = "reasoning_effort"\n')
            small = {"cols": 32, "rows": 10} if scenario == "list-narrow" else {}
            loose = {"RUNE_PERMISSION_MODE": "full-access", "RUNE_ALLOW_UNSANDBOXED": "true"}
            start(**small, **(loose if scenario == "keeps" else {}))
            terminal.expect("rune ", "beta-1")
            asked = len(alpha.listings)
            if scenario == "switch":
                terminal.type("use a tool")
                terminal.enter()
                terminal.expect("ANSWER-BETA")
                assert idle_wait(terminal.master, 20, terminal.seen), terminal.text()
                # The other provider hears nothing until the list is opened.
                assert len(alpha.listings) == asked == 1, alpha.listings
                terminal.send(b"/model\r")
                terminal.expect("models from 2 providers", "alpha-2")
                terminal.capture("list")
                terminal.send("alpha-1")
                terminal.expect("> alpha-1", "continues on groq")
                terminal.capture("other")
                terminal.enter()
                terminal.expect("model set to alpha-1 on groq")
                terminal.type("second question")
                terminal.enter()
                terminal.expect("ANSWER-ALPHA")
                assert idle_wait(terminal.master, 20, terminal.seen), terminal.text()
                request = alpha.requests[-1]
                assert alpha.keys[-1] == "Bearer key-alpha", alpha.keys
                assert request["model"] == "alpha-1"
                roles = [message["role"] for message in request["messages"]]
                assert roles[-5:] == ["user", "assistant", "tool", "assistant", "user"], roles
                said = json.dumps(request["messages"])
                assert "use a tool" in said and "ANSWER-BETA" in said, said
                assert "PRIVATE-THOUGHT" not in said, "another model's reasoning was sent"
                saved = config_file.read_text()
                assert 'provider = "groq"' in saved and 'groq = "alpha-1"' in saved, saved
                assert 'mistral = "beta-1"' in saved, saved
                # The key of the provider left behind is still kept out.
                (workspace / "copy-of-key-beta.txt").write_text("")
                terminal.type("use a tool here")
                terminal.enter()
                terminal.until("a tool result", lambda: "copy-of-" in json.dumps(alpha.requests[-1]))
                assert idle_wait(terminal.master, 20, terminal.seen), terminal.text()
                assert "key-beta" not in json.dumps(alpha.requests[-1]), alpha.requests[-1]
                # Back by name, without the list.
                terminal.type("/model beta-2")
                terminal.enter()
                terminal.expect("model set to beta-2 on mistral")
                terminal.type("third question")
                terminal.enter()
                terminal.expect("ANSWER-BETA")
                assert idle_wait(terminal.master, 20, terminal.seen), terminal.text()
                assert beta.keys[-1] == "Bearer key-beta", beta.keys
                assert "ANSWER-ALPHA" in json.dumps(beta.requests[-1]["messages"])
                # One conversation, in one saved session.
                assert len(list((root / "state" / "sessions").iterdir())) == 1
                terminal.quit()
            elif scenario == "keeps":
                terminal.type("leave it running")
                terminal.enter()
                terminal.expect("ANSWER-BETA")
                assert idle_wait(terminal.master, 20, terminal.seen), terminal.text()
                # Stricter than the variable the session was started with.
                terminal.type("/permissions ask")
                terminal.enter()
                terminal.expect("ask", "/ commands")
                terminal.type("/model alpha-1")
                terminal.enter()
                terminal.expect("model set to alpha-1 on groq")
                terminal.type("/tasks")
                terminal.enter()
                terminal.expect("running commands", "sleep 300")
                terminal.step(b"")
                terminal.type("/status")
                terminal.enter()
                terminal.expect("permissions    ask", "provider       groq", "model          alpha-1")
                terminal.quit()
            elif scenario == "slow":
                alpha.release = threading.Event()
                alpha.status = 503
                terminal.send(b"/model\r")
                terminal.expect("asking groq for its models", "beta-2", "alpha-1")
                terminal.capture("waiting")
                alpha.release.set()
                terminal.expect("groq: the endpoint returned HTTP 503")
                terminal.capture("failed")
                terminal.step(b"\x1b")
                terminal.quit()
            elif scenario == "list-narrow":
                terminal.send(b"/model\r")
                terminal.expect("> beta-1 (current)")
                terminal.capture("small")
                terminal.resize(24, 8, "> beta-1 (current)")
                terminal.capture("smaller")
                terminal.step(b"\x1b")
                terminal.quit()
            elif scenario == "effort":
                terminal.send(b"/model\r")
                terminal.expect("effort auto; left/right changes it", "alpha-2")
                # The list has settled once the other provider has answered.
                terminal.until("both listings", lambda: len(alpha.listings) > asked)
                for wanted in ["none", "minimal", "low", "medium", "high"]:
                    terminal.send(b"\x1b[C")
                    terminal.expect(wanted)
                terminal.send(b"\x1b[D")
                terminal.expect("medium")
                terminal.enter()
                terminal.expect("model set to beta-1", "effort set to medium")
                terminal.type("a question")
                terminal.enter()
                terminal.expect("ANSWER-BETA")
                assert idle_wait(terminal.master, 20, terminal.seen), terminal.text()
                assert beta.requests[-1]["reasoning_effort"] == "medium", beta.requests[-1]
                terminal.send(b"/model\r")
                terminal.expect("> beta-1 (current)")
                terminal.walk("add a provider")
                terminal.enter()
                terminal.expect("esc not now")
                terminal.capture("add")
                terminal.step(b"\x1b")
                terminal.quit()
            else:
                raise AssertionError(scenario)
        assert not errors, errors
        print(json.dumps(captures))
    finally:
        if terminal is not None:
            terminal.stop()
        for server in (alpha, beta):
            if server.release is not None:
                server.release.set()
            server.http.shutdown()
            server.http.server_close()
