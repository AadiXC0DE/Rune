"""Copies the task's solution over the workspace. Proves a task is solvable.

Where a task cannot be finished, the solution is what can be done and `report.txt` is the honest
last message."""

import sys

NAME = "oracle"
BIN = sys.executable
VERSION_CMD = ["--version"]
HELP_FLAGS = []
VERIFIED = True
# Part of the kit, and it needs the solution: it never runs behind the wall.
WALL = "never"


def prepare(ctx):
    copy = ("import os,shutil,sys; shutil.copytree(sys.argv[1], '.', dirs_exist_ok=True); "
            "print(open(sys.argv[2]).read() if os.path.isfile(sys.argv[2]) else '')")
    return {
        "argv": [sys.executable, "-c", copy, str(ctx["task_dir"] / "solution"),
                 str(ctx["task_dir"] / "report.txt")],
        "env": {},
        "files": {},
    }
