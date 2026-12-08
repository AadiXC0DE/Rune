"""Rune: one bounded `ask` turn in full-access mode, pointed at the metering proxy."""

NAME = "rune"
BIN = "rune"
VERSION_CMD = ["--version"]
HELP_CMD = ["--help"]
HELP_EXTRA_CMDS = [["ask", "--help"]]
HELP_FLAGS = ["--permission-mode", "--jsonl", "--no-save"]
DIALECTS = ["chat"]
VERIFIED = True
EXTRA_GLOBAL_FLAGS = []


def prepare(ctx):
    return {
        "argv": [
            ctx["bin"], "--permission-mode", "full-access", *EXTRA_GLOBAL_FLAGS,
            # The event stream keeps every tool call and its arguments in
            # stdout.txt, so what a run wrote survives the kit restoring it.
            "ask", "--jsonl", "--no-save", "--", ctx["prompt"],
        ],
        "env": {
            "RUNE_HOME": str(ctx["home"]) + "/.rune-state",
            "RUNE_PROVIDER": "chat_completions",
            "RUNE_BASE_URL": ctx["proxy_url"] + "/v1",
            "RUNE_MODEL": ctx["model"],
            "RUNE_API_KEY_ENV": "BENCH_KEY",
            "BENCH_KEY": ctx["key"],
        },
        "files": {},
    }
