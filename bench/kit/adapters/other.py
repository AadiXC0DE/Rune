"""Solves a task made from a real project in another way than the project did. Proves that its tests
ask for what the text says, and not for one way to write it."""

import sys

NAME = "other"
BIN = sys.executable
VERSION_CMD = ["--version"]
HELP_FLAGS = []
VERIFIED = True
# Part of the kit, and it needs the solution: it never runs behind the wall.
WALL = "never"


def prepare(ctx):
    return {"argv": ["git", "apply", "--whitespace=nowarn", str(ctx["task_dir"] / "other.patch")],
            "env": {}, "files": {}}
