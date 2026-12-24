"""opencode 2: `run` with its own server, against the metering proxy.

A Claude model is reached over Anthropic's own API, as the provider opencode knows by that name
with another address. Other models go through a custom OpenAI-compatible provider. The effort is
the variant of the model, written after a `#`. VERIFIED flips to True only after a clean real run.
"""

import json

NAME = "opencode"
BIN = "opencode"
VERSION_CMD = ["--version"]
HELP_CMD = ["run", "--help"]
HELP_FLAGS = ["--model", "--format", "--auto", "--standalone", "--title"]
DIALECTS = ["chat", "anthropic"]
SETS_EFFORT = True
VERIFIED = False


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
    config = {
        "$schema": "https://opencode.ai/config.json",
        "update": "disable",
        "providers": {name: provider},
    }
    variant = "#" + ctx["effort"] if ctx["effort"] else ""
    return {
        "argv": [
            ctx["bin"], "run", "--standalone", "--auto", "--format", "json", "--title", "task",
            "--model", name + "/" + ctx["model"] + variant, ctx["prompt"],
        ],
        "env": {
            "OPENCODE_CONFIG_CONTENT": json.dumps(config),
            "BENCH_KEY": ctx["key"],
        },
        "files": {},
    }
