"""pi: print mode against the metering proxy.

A Claude model is reached over Anthropic's own API, as the provider pi knows by that name with
another address, so everything pi knows about the model holds. Other models go through a custom
provider declared in the agent's models file. VERIFIED flips to True only after a clean real run.
"""

import json

NAME = "pi"
BIN = "pi"
VERSION_CMD = ["--version"]
HELP_CMD = ["--help"]
HELP_FLAGS = ["--print", "--mode", "--no-session", "--provider", "--model", "--thinking"]
DIALECTS = ["chat", "anthropic"]
SETS_EFFORT = True
VERIFIED = False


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
    return {
        "argv": [
            ctx["bin"], "--print", "--mode", "json", "--no-session", "--provider", name,
            "--model", ctx["model"], *(["--thinking", ctx["effort"]] if ctx["effort"] else []),
            ctx["prompt"],
        ],
        "env": {"BENCH_KEY": ctx["key"], "PI_OFFLINE": "1"},
        "files": {".pi/agent/models.json": json.dumps({"providers": {name: provider}}, indent=2) + "\n"},
    }
