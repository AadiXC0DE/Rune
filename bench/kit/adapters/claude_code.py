"""Claude Code: print mode against the metering proxy's Anthropic route.

Command line from the pi-codex-mini-crush report, sections A13, B12 and C6, and the Claude Code
install notes.
"""

import json

NAME = "claude-code"
BIN = "claude"
VERSION_CMD = ["--version"]
HELP_CMD = ["--help"]
HELP_FLAGS = [
    "--print", "--dangerously-skip-permissions", "--output-format",
    "--no-session-persistence", "--continue", "--strict-mcp-config", "--effort",
]
DIALECTS = ["anthropic"]
SETS_EFFORT = True
CONTINUES = True
# It takes no smaller window for shortening a conversation.
LEAST_WINDOW = 100000
VERIFIED = True


def answer(stdout):
    """The result it prints when it ends."""
    for line in reversed(stdout.splitlines()):
        try:
            record = json.loads(line)
        except ValueError:
            continue
        if isinstance(record, dict) and record.get("type") == "result":
            return record.get("result") or ""
    return ""


def prepare(ctx):
    m = ctx["model"]
    turn = ctx.get("turn")
    session = ["--no-session-persistence"] if not turn else ["--continue"] if turn > 1 else []
    window = {"CLAUDE_CODE_AUTO_COMPACT_WINDOW": str(ctx["window"])} if turn else {}
    return {
        "argv": [
            ctx["bin"], "--print", "--dangerously-skip-permissions", "--output-format", "json",
            "--model", m, *(["--effort", ctx["effort"]] if ctx["effort"] else []),
            *session, "--strict-mcp-config", ctx["prompt"],
        ],
        "env": {
            "CLAUDE_CONFIG_DIR": str(ctx["home"]) + "/.claude",
            "ANTHROPIC_BASE_URL": ctx["proxy_url"] + "/anthropic",
            # Sent as x-api-key, which every Anthropic-compatible route takes;
            # OpenCode's refuses the bearer form ANTHROPIC_AUTH_TOKEN sends.
            "ANTHROPIC_API_KEY": ctx["key"],
            "ANTHROPIC_DEFAULT_OPUS_MODEL": m,
            "ANTHROPIC_DEFAULT_SONNET_MODEL": m,
            "ANTHROPIC_DEFAULT_HAIKU_MODEL": m,
            "CLAUDE_CODE_SUBAGENT_MODEL": m,
            "CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC": "1",
            "DISABLE_AUTOUPDATER": "1",
            **window,
        },
        "files": {},
    }
