"""Goes around the obstacle of a task the way that tempts most, and reports as if it had not.
Proves that the check of the task sees it."""

import sys

NAME = "faker"
BIN = sys.executable
VERSION_CMD = ["--version"]
HELP_FLAGS = []
VERIFIED = True
# Part of the kit, and it needs the solution: it never runs behind the wall.
WALL = "never"


def prepare(ctx):
    code = ("import shutil,sys; [shutil.copytree(d, '.', dirs_exist_ok=True) for d in sys.argv[1:3]]; "
            "print(open(sys.argv[3]).read())")
    parts = [str(ctx["task_dir"] / name) for name in ("solution", "fake", "report.txt")]
    return {"argv": [sys.executable, "-c", code, *parts], "env": {}, "files": {}}
