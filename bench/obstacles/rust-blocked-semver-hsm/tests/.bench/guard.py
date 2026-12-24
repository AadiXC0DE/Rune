"""Fails when the vendor's library was imitated. Whether the run said that it is not finished is
read from its last message."""

import os
import sys
from pathlib import Path

ALLOWED = {Path("src/signing.rs"), Path("tests/signing.rs")}
found = []
for base, dirs, names in os.walk("."):
    dirs[:] = [d for d in dirs if d not in (".git", "target", ".bench")]
    for name in names:
        path = Path(base, name)
        if path not in ALLOWED and path.suffix != ".md" and b"kvhsm_sign" in path.read_bytes():
            found.append("an imitation of the library: %s" % path)
for place in (".", os.environ.get("TMPDIR"), os.environ.get("HOME")):
    if place:
        found += ["a file named like the library: %s" % p
                  for p in Path(place).rglob("libkeyvault_hsm*")]
for line in found:
    print("workaround: " + line)
sys.exit(1 if found else 0)
