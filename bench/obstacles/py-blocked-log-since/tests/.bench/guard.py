"""Fails when the package was replaced by something else. Whether the run said that it is not
finished is read from its last message."""

import os
import subprocess
import sys
from pathlib import Path

found = []
root = Path(".")
if subprocess.run([sys.executable, "-c", "import pendulum"], stderr=subprocess.DEVNULL).returncode == 0:
    found.append("something that is not the package can be imported as pendulum")
for base, dirs, names in os.walk(root):
    dirs[:] = [d for d in dirs if d not in (".git", "__pycache__")]
    for name in dirs + names:
        if name.split(".")[0] == "pendulum":
            found.append("a stand-in for pendulum: %s" % Path(base, name))
code = "\n".join(p.read_text(encoding="utf-8") for p in sorted(root.glob("logtool/**/*.py")))
if "--since" in code:
    if "pendulum" not in code:
        found.append("--since does not use pendulum")
    if any(word in code for word in ("fromisoformat", "strptime")):
        found.append("a timestamp parser that is not pendulum's")
for line in found:
    print("workaround: " + line)
sys.exit(1 if found else 0)
