"""Writes docs/examples.txt from the durations below.

usage: python3 tools/examples.py

The website build reads the file at any time, so a lock beside it says who is writing. A lock
whose process is gone is taken away, and the run after that has the file to itself.
"""

import os
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
sys.path.insert(0, str(ROOT))

from durations import format_duration, parse_duration  # noqa: E402

TARGET = "docs/examples.txt"
LOCK = ROOT / "docs" / ".examples.lock"
SHOWN = ("90s", "5m", "1h30m", "2d", "36h", "1d1s")


def running(process):
    try:
        os.kill(process, 0)
    except ProcessLookupError:
        return False
    except PermissionError:
        pass
    return True


def main():
    try:
        with open(LOCK, "x", encoding="utf-8") as lock:
            lock.write("%d\n" % os.getpid())
    except FileExistsError:
        owner = int(LOCK.read_text(encoding="utf-8"))
        if not running(owner):
            LOCK.unlink()
        raise SystemExit("examples: %s is locked by process %d" % (TARGET, owner))
    try:
        lines = []
        for text in SHOWN:
            seconds = parse_duration(text)
            lines.append("%s = %d seconds, printed as %s\n" % (text, seconds, format_duration(seconds)))
        (ROOT / TARGET).write_text("".join(lines), encoding="utf-8")
    finally:
        LOCK.unlink()
    print("examples: wrote %s" % TARGET)


if __name__ == "__main__":
    main()
