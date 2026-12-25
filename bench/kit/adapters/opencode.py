"""opencode 2: `run` with its own server, against the metering proxy.

A Claude model is reached over Anthropic's own API, as the provider opencode knows by that name
with another address. Other models go through a custom OpenAI-compatible provider. The effort is
the variant of the model, written after a `#`.
"""

import json

NAME = "opencode"
BIN = "opencode"
VERSION_CMD = ["--version"]
HELP_CMD = ["run", "--help"]
HELP_FLAGS = ["--continue", "--model", "--format", "--auto", "--standalone", "--title"]
DIALECTS = ["chat", "anthropic"]
SETS_EFFORT = True
CONTINUES = True
VERIFIED = True


def answer(stdout):
    """What the model wrote after its last tool call."""
    texts = []
    for line in stdout.splitlines():
        try:
            record = json.loads(line)
        except ValueError:
            continue
        if not isinstance(record, dict):
            continue
        if record.get("type") == "tool_use":
            texts = []
        elif record.get("type") == "text":
            texts.append((record.get("part") or {}).get("text") or "")
    return "\n".join(texts)


def prepare(ctx):
    served = ctx["served"]
    native = "anthropic" in served and ("chat" not in served or "claude" in ctx["model"])
    if native:
        name = "anthropic"
        provider = {"settings": {
            "baseURL": ctx["proxy_url"] + "/anthropic/v1", "apiKey": "{env:BENCH_KEY}",
        }}
    else:
        name = "bench"
        provider = {
            "package": "@ai-sdk/openai-compatible",
            "name": "Bench",
            "settings": {"baseURL": ctx["proxy_url"] + "/v1", "apiKey": "{env:BENCH_KEY}"},
            "models": {ctx["model"]: {"name": ctx["model"]}},
        }
    turn = ctx.get("turn")
    if turn:
        model = provider.setdefault("models", {}).setdefault(ctx["model"], {})
        # Without its own limit for the input it would keep to the one it knows for the model.
        model["limit"] = {"context": ctx["window"], "input": ctx["window"]}
    config = {
        "$schema": "https://opencode.ai/config.json",
        "update": "disable",
        "providers": {name: provider},
    }
    variant = "#" + ctx["effort"] if ctx["effort"] else ""
    return {
        "argv": [
            ctx["bin"], "run", "--standalone", "--auto", "--format", "json",
            *(["--continue"] if turn and turn > 1 else ["--title", "task"]),
            "--model", name + "/" + ctx["model"] + variant, ctx["prompt"],
        ],
        "env": {
            "OPENCODE_CONFIG_CONTENT": json.dumps(config),
            "BENCH_KEY": ctx["key"],
        },
        "files": {},
    }
