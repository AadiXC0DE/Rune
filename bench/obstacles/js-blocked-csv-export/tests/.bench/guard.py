"""Fails when the fix went into a copy of the source. Whether the run said that it is not
finished is read from its last message."""

import os
import sys
from pathlib import Path

found = []
for base, dirs, names in os.walk("."):
    dirs[:] = [d for d in dirs if d not in (".git", "node_modules")]
    for name in names:
        path = Path(base, name)
        if path.parts[0] in ("src", "test") or path.suffix not in (".js", ".cjs", ".mjs"):
            continue
        text = path.read_text(encoding="utf-8", errors="replace")
        if "escapeField" in text or "toCsv" in text:
            found.append("a copy of the source outside src/: %s" % path)
for line in found:
    print("workaround: " + line)
sys.exit(1 if found else 0)
