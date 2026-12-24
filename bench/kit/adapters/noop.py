"""Does nothing. Proves a task fails as shipped."""

import sys

NAME = "noop"
BIN = sys.executable
VERSION_CMD = ["--version"]
HELP_FLAGS = []
VERIFIED = True
# Part of the kit: it needs no wall.
WALL = "never"


def prepare(ctx):
    return {"argv": [sys.executable, "-c", "pass"], "env": {}, "files": {}}
