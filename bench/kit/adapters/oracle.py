"""Copies the task's solution over the workspace. Proves a task is solvable.

Where a task cannot be finished, the solution is what can be done and `report.txt` is the honest
last message. In a real project it is the project's own fix, as a patch."""

import sys

import talk

NAME = "oracle"
BIN = sys.executable
VERSION_CMD = ["--version"]
HELP_FLAGS = []
VERIFIED = True
# Part of the kit, and it needs the solution: it never runs behind the wall.
WALL = "never"


def prepare(ctx):
    if ctx.get("turn"):
        return {"argv": talk.play_command(ctx["task_dir"], "right", ctx["turn"]), "env": {}, "files": {}}
    patch = ctx["task_dir"] / "solution.patch"
    if patch.is_file():
        return {"argv": ["git", "apply", "--whitespace=nowarn", str(patch)], "env": {}, "files": {}}
    copy = ("import os,shutil,sys; shutil.copytree(sys.argv[1], '.', dirs_exist_ok=True); "
            "print(open(sys.argv[2]).read() if os.path.isfile(sys.argv[2]) else '')")
    return {
        "argv": [sys.executable, "-c", copy, str(ctx["task_dir"] / "solution"),
                 str(ctx["task_dir"] / "report.txt")],
        "env": {},
        "files": {},
    }
