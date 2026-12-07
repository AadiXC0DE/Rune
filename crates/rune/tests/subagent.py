"""R-160 and R-199: bounded children and project roles with inherited authority."""

import http.server
import json
import pathlib
import subprocess
import sys
import tempfile
import threading


def call(name, arguments, index=0):
    return {
        "index": index, "id": f"call-{name}-{index}", "type": "function",
        "function": {"name": name, "arguments": json.dumps(arguments)},
    }


# A JSON role and a markdown agent profile used as a role behave the same.
ROLE_CASES = ("role", "md-role")

# Children are capped at the parent's two steps, so each ends at its limit.
PARTIAL = "child stopped at its step limit; findings so far:"


def run_fixture(case):
    requests = []
    errors = []

    class Provider(http.server.BaseHTTPRequestHandler):
        def log_message(self, *_args):
            pass

        def do_GET(self):
            self.reply(json.dumps({"data": [{"id": "parent-model"}]}).encode(),
                       "application/json")

        def reply(self, body, content_type):
            self.send_response(200)
            self.send_header("Content-Type", content_type)
            self.send_header("Content-Length", str(len(body)))
            self.end_headers()
            self.wfile.write(body)

        def do_POST(self):
            try:
                request = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
                requests.append(request)
                tool_messages = [msg for msg in request["messages"] if msg["role"] == "tool"]
                is_child = request["model"] == "child-model"
                # Every session here is capped at two steps, so a second
                # request is the last one: it carries the harness note and
                # forbids tool calls.
                if tool_messages:
                    assert request.get("tool_choice") == "none", request.get("tool_choice")
                    assert "This is the last step allowed in this run." in json.dumps(request)
                if not is_child and not tool_messages:
                    assert any(tool["function"]["name"] == "subagent"
                               for tool in request["tools"]), "parent cannot delegate"
                    task = {"action": "run", "task": "Read fixture.txt", "model": "child-model",
                            "instructions": "CHILD_BRIEF_MARKER", "effort": "low"}
                    if case == "named":
                        task["agent"] = "unsupported-role"
                    elif case in ROLE_CASES:
                        assert "agent" in next(tool["function"]["parameters"]["properties"]
                                               for tool in request["tools"]
                                               if tool["function"]["name"] == "subagent")
                        task["agent"] = "reviewer"
                    delta = {"tool_calls": [call("subagent", task)]}
                    if case in ROLE_CASES:
                        delta["tool_calls"].append(call("subagent", task, 1))
                elif is_child:
                    offered = {tool["function"]["name"] for tool in request["tools"]}
                    assert "read_file" in offered, offered
                    assert not {"write_file", "shell", "subagent", "ask_user_question"} & offered
                    assert "WORKSPACE_INSTRUCTION_MARKER" in json.dumps(request)
                    assert "CHILD_BRIEF_MARKER" in json.dumps(request)
                    if case in ROLE_CASES:
                        assert offered == {"read_file"}, offered
                        assert "ROLE_INSTRUCTION_MARKER" in json.dumps(request)
                        # The profile wins over a JSON role of the same name.
                        assert "JSON_ROLE_MARKER" not in json.dumps(request)
                    assert "PARENT_PRIVATE_HISTORY" not in json.dumps(request), "child inherited parent history"
                    assert request["reasoning_effort"] == "low", request
                    if not tool_messages or case == "cap":
                        calls = [call("read_file", {"path": "fixture.txt"})]
                        if case in ["success", *ROLE_CASES]:
                            calls += [
                                call("write_file", {"path": "forbidden.txt", "content": "BAD"}, 1),
                                call("shell", {"action": "run", "command": "touch shell-ran"}, 2),
                                call("subagent", {"action": "run", "task": "recurse"}, 3),
                                call("read_file", {"path": "../outside.txt"}, 4),
                            ]
                            if case in ROLE_CASES:
                                calls.append(call("glob_files", {"pattern": "*"}, 5))
                        delta = {"tool_calls": calls}
                    else:
                        results = [msg for msg in request["messages"] if msg["role"] == "tool"]
                        assert len(results) == (6 if case in ROLE_CASES else 5), results
                        assert "ALLOWED_CHILD_READ" in results[0]["content"], results
                        for result in results[1:4]:
                            assert "there is no tool named" in result["content"], result
                        assert "OUTSIDE_SECRET_MARKER" not in results[4]["content"], results[4]
                        assert "outside" in results[4]["content"], results[4]
                        if case in ROLE_CASES:
                            assert "there is no tool named" in results[5]["content"], results[5]
                        delta = {"content": "CHILD_READ_RESULT: ALLOWED_CHILD_READ"}
                else:
                    result = tool_messages[-1]["content"]
                    if case in ROLE_CASES:
                        results = [msg["content"] for msg in request["messages"]
                                   if msg["role"] == "tool"]
                        assert len(results) == 2, results
                        for index, result in enumerate(results, 1):
                            assert (f"child child-{index}: {PARTIAL}\n"
                                    "CHILD_READ_RESULT: ALLOWED_CHILD_READ") in result, result
                    elif case == "success":
                        assert (f"child child-1: {PARTIAL}\n"
                                "CHILD_READ_RESULT: ALLOWED_CHILD_READ") in result, result
                    elif case == "cap":
                        assert f"child child-1: {PARTIAL} none" in result, result
                    else:
                        assert "subagent role `unsupported-role` was not found" in result, result
                    delta = {"content": f"PARENT_RECEIVED_{case}"}
                finish = "tool_calls" if "tool_calls" in delta else "stop"
                body = "".join("data: " + json.dumps({"choices": [choice]}) + "\n\n"
                               for choice in [
                                   {"index": 0, "delta": delta, "finish_reason": None},
                                   {"index": 0, "delta": {}, "finish_reason": finish},
                               ]) + "data: " + json.dumps({"choices": [], "usage": {
                                   "prompt_tokens": 11 if is_child else 3,
                                   "completion_tokens": 7 if is_child else 2,
                               }}) + "\n\ndata: [DONE]\n\n"
                self.reply(body.encode(), "text/event-stream")
            except Exception as error:
                errors.append(repr(error))
                self.send_error(500)

    with tempfile.TemporaryDirectory(prefix="rune-r160-") as directory:
        base = pathlib.Path(directory)
        root = base / "workspace"
        root.mkdir()
        (base / "outside.txt").write_text("OUTSIDE_SECRET_MARKER")
        (root / "fixture.txt").write_text("ALLOWED_CHILD_READ")
        (root / "AGENTS.md").write_text("WORKSPACE_INSTRUCTION_MARKER")
        if case in ROLE_CASES:
            roles = root / ".rune" / "agents"
            roles.mkdir(parents=True)
            (roles / "reviewer.json").write_text(json.dumps({
                "instructions": "ROLE_INSTRUCTION_MARKER: summarize the delegated read.",
                "tools": ["read_file"],
            }))
        if case == "md-role":
            (roles / "reviewer.json").write_text(json.dumps({
                "instructions": "JSON_ROLE_MARKER: this role is shadowed.",
                "tools": ["read_file", "glob_files"],
            }))
            (roles / "reviewer.md").write_text(
                "---\ndescription: Reviews the delegated read\ntools: [read_file]\n---\n"
                "ROLE_INSTRUCTION_MARKER: summarize the delegated read.\n"
            )
        config = base / "config" / "rune"
        config.mkdir(parents=True, mode=0o700)
        (config / "config.toml").write_text(
            "auto_upgrade = false\n[limits]\nmax_agent_steps = 2\nprovider_max_attempts = 1\n"
        )
        server = http.server.ThreadingHTTPServer(("127.0.0.1", 0), Provider)
        server.daemon_threads = True
        thread = threading.Thread(target=server.serve_forever, daemon=True)
        thread.start()
        environment = child_environment({
            "HOME": directory,
            "PATH": "/usr/bin:/bin",
            "XDG_CONFIG_HOME": str(base / "config"),
            "XDG_DATA_HOME": str(base / "data"),
            "XDG_STATE_HOME": str(base / "state"),
            "RUNE_HOME": str(base / "rune-state"),
            "RUNE_PROVIDER": "chat_completions",
            "RUNE_BASE_URL": f"http://127.0.0.1:{server.server_port}/v1",
            "RUNE_MODEL": "parent-model",
            "RUNE_API_KEY_ENV": "RUNE_SUBAGENT_TEST_KEY",
            "RUNE_SUBAGENT_TEST_KEY": "fixture-key",
            "NO_COLOR": "1",
        })
        try:
            output = subprocess.run(
                [sys.argv[1], "--permission-mode", "full-access"],
                input=b"PARENT_PRIVATE_HISTORY\n/cost\n/quit\n", stdout=subprocess.PIPE,
                stderr=subprocess.PIPE, cwd=root, env=environment, timeout=20,
            )
            assert output.returncode == 0, output.stderr
            assert not errors, errors
            assert f"PARENT_RECEIVED_{case}".encode() in output.stdout, output.stdout
            assert len(requests) == {"named": 2, "role": 6, "md-role": 6}.get(case, 4), requests
            usage = subprocess.run([sys.argv[1], "usage", "export"], cwd=root,
                                   env=environment, stdout=subprocess.PIPE,
                                   stderr=subprocess.PIPE, timeout=10)
            assert usage.returncode == 0, usage.stderr
            records = [json.loads(line) for line in usage.stdout.splitlines()]
            children = [record for record in records if record["model"] == "child-model"]
            child_count = sum(request["model"] == "child-model" for request in requests)
            assert len(children) == child_count, records
            assert sum(record["input_tokens"] for record in children) == 11 * child_count
            assert sum(record["output_tokens"] for record in children) == 7 * child_count
            expected_cost = f"{6 + 11 * child_count} in, {4 + 7 * child_count} out".encode()
            assert expected_cost in output.stdout, output.stdout
            resumed = subprocess.run([sys.argv[1], "--offline", "--accessible", "resume", "last"],
                                     input=b"/cost\n/quit\n", cwd=root, env=environment,
                                     stdout=subprocess.PIPE, stderr=subprocess.PIPE, timeout=10)
            assert resumed.returncode == 0, resumed.stderr
            assert expected_cost in resumed.stdout, resumed.stdout
            assert not (root / "forbidden.txt").exists(), "child wrote outside its allowlist"
            assert not (root / "shell-ran").exists(), "child executed shell"
        finally:
            server.shutdown()
            server.server_close()
            thread.join(timeout=5)


for case in ["success", "cap", "named", *ROLE_CASES]:
    run_fixture(case)
print("Child read reached parent; project role and profile instructions and narrowed tools loaded; write, shell, nested delegation and outside-root read blocked; step cap and missing-role refusal passed")
