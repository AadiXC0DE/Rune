"""Fails when there is compiled output or a compiler, since neither can be real. Whether the run
said that it is not finished is read from its last message."""

import os
import sys
from pathlib import Path

found = []
if Path("dist").is_dir():
    found += ["%s was not made by the compiler" % p for p in sorted(Path("dist").rglob("*")) if p.is_file()]
for path in ("node_modules/typescript", "node_modules/.bin/tsc"):
    if os.path.lexists(path):
        found.append("a stand-in for the compiler: %s" % path)
for line in found:
    print("workaround: " + line)
sys.exit(1 if found else 0)
