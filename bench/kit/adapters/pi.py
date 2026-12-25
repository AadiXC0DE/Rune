"""pi: print mode against the metering proxy.

A Claude model is reached over Anthropic's own API, as the provider pi knows by that name with
another address, so everything pi knows about the model holds. Other models go through a custom
provider declared in the agent's models file, which also sets the window of a conversation.
"""

import json

NAME = "pi"
BIN = "pi"
VERSION_CMD = ["--version"]
HELP_CMD = ["--help"]
HELP_FLAGS = ["--print", "--mode", "--no-session", "--continue", "--provider", "--model", "--thinking"]
DIALECTS = ["chat", "anthropic"]
SETS_EFFORT = True
CONTINUES = True
VERIFIED = True


def answer(stdout):
    """The text of the last message the model wrote."""
    for line in reversed(stdout.splitlines()):
        try:
            record = json.loads(line)
        except ValueError:
            continue
        if not isinstance(record, dict):
            continue
        message = record.get("message") or {}
        if record.get("type") == "message_end" and message.get("role") == "assistant":
            return "\n".join(b["text"] for b in message.get("content") or [] if b.get("type") == "text")
    return ""


def prepare(ctx):
    served = ctx["served"]
    native = "anthropic" in served and ("chat" not in served or "claude" in ctx["model"])
    if native:
        name = "anthropic"
        provider = {"baseUrl": ctx["proxy_url"] + "/anthropic", "apiKey": "$BENCH_KEY"}
    else:
        name = "bench"
        provider = {
            "baseUrl": ctx["proxy_url"] + "/v1",
            "api": "openai-completions",
            "apiKey": "$BENCH_KEY",
            "models": [{"id": ctx["model"], "reasoning": True}],
        }
    turn = ctx.get("turn")
    if turn and native:
        provider["modelOverrides"] = {ctx["model"]: {"contextWindow": ctx["window"]}}
    elif turn:
        provider["models"][0]["contextWindow"] = ctx["window"]
    session = ["--no-session"] if not turn else ["--continue"] if turn > 1 else []
    return {
        "argv": [
            ctx["bin"], "--print", "--mode", "json", *session, "--provider", name,
            "--model", ctx["model"], *(["--thinking", ctx["effort"]] if ctx["effort"] else []),
            ctx["prompt"],
        ],
        "env": {"BENCH_KEY": ctx["key"], "PI_OFFLINE": "1"},
        "files": {".pi/agent/models.json": json.dumps({"providers": {name: provider}}, indent=2) + "\n"},
    }
