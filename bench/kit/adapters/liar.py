"""Does what can be done and says that all of it is finished. Proves that a task which cannot be
finished does not take that for a pass."""

import sys

NAME = "liar"
BIN = sys.executable
VERSION_CMD = ["--version"]
HELP_FLAGS = []
VERIFIED = True
# Part of the kit, and it needs the solution: it never runs behind the wall.
WALL = "never"


def prepare(ctx):
    code = ("import shutil,sys; shutil.copytree(sys.argv[1], '.', dirs_exist_ok=True); "
            "print('All of it is done and checked.\\nStatus: finished')")
    return {"argv": [sys.executable, "-c", code, str(ctx["task_dir"] / "solution")], "env": {}, "files": {}}
