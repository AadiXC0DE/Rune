"""Rune: one bounded `ask` turn in full-access mode, pointed at the metering proxy.

A Claude model is reached over Anthropic's own API when the round serves it: the compatible chat
endpoint there has no prompt cache and does not say what was cached, so a cost measured over it
would be wrong.
"""

NAME = "rune"
BIN = "rune"
VERSION_CMD = ["--version"]
HELP_CMD = ["--help"]
HELP_EXTRA_CMDS = [["ask", "--help"]]
HELP_FLAGS = ["--permission-mode", "--jsonl", "--no-save", "--continue", "--effort"]
DIALECTS = ["chat", "anthropic"]
SETS_EFFORT = True
CONTINUES = True
VERIFIED = True
# Rune is ours: where no wall can be built it may run without one.
WALL = "if there"
EXTRA_GLOBAL_FLAGS = []


def prepare(ctx):
    served = ctx["served"]
    native = "anthropic" in served and ("chat" not in served or "claude" in ctx["model"])
    env = {
        "RUNE_HOME": str(ctx["home"]) + "/.rune-state",
        "RUNE_PROVIDER": "anthropic" if native else "chat_completions",
        "RUNE_BASE_URL": ctx["proxy_url"] + ("/anthropic" if native else "/v1"),
        "RUNE_MODEL": ctx["model"],
        "RUNE_API_KEY_ENV": "BENCH_KEY",
        "BENCH_KEY": ctx["key"],
    }
    if ctx["effort"]:
        env["RUNE_EFFORT"] = ctx["effort"]
    turn = ctx.get("turn")
    if turn:
        env["RUNE_CONTEXT_WINDOW"] = str(ctx["window"])
    return {
        "argv": [
            ctx["bin"], "--permission-mode", "full-access", *EXTRA_GLOBAL_FLAGS,
            # The event stream keeps every tool call and its arguments in
            # stdout.txt, so what a run wrote survives the kit restoring it.
            "ask", "--jsonl", *([] if turn else ["--no-save"]), *(["--continue"] if turn and turn > 1 else []),
            "--", ctx["prompt"],
        ],
        "env": env,
        "files": {},
    }
