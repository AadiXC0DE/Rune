#!/usr/bin/env python3
"""Fills the table of five numbers in the README from what bench/nomodel.py measured on a release.

    python3 bench/nomodel.py --archive rune-VERSION-TARGET.tar.gz --out numbers   # on each system
    python3 scripts/readme-numbers.py numbers/nomodel-*.json
    python3 scripts/readme-numbers.py --clear

One column for each file, in the order given. Refuses a build that is no release, files of
different versions, and a measurement with a failure in it, so the table never shows what
nobody can download. Standard library only.
"""

import argparse
import json
import re
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
BEGIN, END = "<!-- five numbers -->", "<!-- /five numbers -->"
SYSTEMS = {"linux": "Linux", "windows": "Windows 11", "macos": "macOS"}
AFTER = ("`python3 bench/nomodel.py $(command -v rune)` repeats this on your machine in a few minutes, without\n"
         "a key. It says nothing about how well a model solves a task.")


def refuse(message):
    raise SystemExit(f"readme-numbers: {message}")


def share(row, what):
    """`10 of 10` from a note such as `11 requests; 10 of 10 extend the one before`."""
    found = re.search(rf"(\d+ of \d+) {what}", row["note"])
    return found[1] if found else refuse(f"no `N of M {what}` in the note of {row['number']}")


ROWS = [
    ("Installed size", "A1", "Installed", lambda row: f"{row['median']:.1f} MiB"),
    ("Memory of an open, idle session of an editor", "A4", None, lambda row: f"{row['median']:.1f} MiB"),
    ("First request to the model, before your own files", "A6", None, lambda row: f"{row['median']:,.0f} bytes"),
    ("Requests that repeat the last one unchanged, so a provider can cache it", "A7", None,
     lambda row: share(row, "extend")),
    ("Times 1,000 files a command changed were restored exactly", "A8", None, lambda row: share(row, "exact")),
]


def column(path):
    """The version, the system and the five cells of one file."""
    record = json.loads(Path(path).read_text(encoding="utf-8"))
    if record.get("failures"):
        refuse(f"{path} holds a failure: {record['failures'][0]}")
    version = re.fullmatch(r"rune (\d+\.\d+\.\d+) \(stable, .*\)", record["versions"].get("rune", ""))
    if not version or not any(row["name"] == "Download" for row in record["rows"]):
        refuse(f"{path} is not of a released archive; measure one with --archive")
    if record["options"]["rewrites"] != 1000:
        refuse(f"{path} restored another number of files than 1,000")
    cells = []
    for _, number, name, show in ROWS:
        rows = [row for row in record["rows"]
                if row["number"] == number and row["program"] == "rune" and name in (None, row["name"])]
        cells.append(show(rows[0]) if rows else refuse(f"{path} has no {number}"))
    machine = record["machine"]
    windows = machine["system"].startswith("Windows ")
    system = "windows" if windows else "macos" if machine["system"].startswith("macOS") else "linux"
    arch = {"x86_64": " x86-64", "AMD64": "", "aarch64": " arm64", "arm64": " arm64"}.get(machine["architecture"], "")
    return version[1], SYSTEMS[system] + arch, cells


def table(paths):
    columns = [column(path) for path in paths]
    versions = sorted({version for version, _, _ in columns})
    if len(versions) != 1:
        refuse(f"the files are of different versions: {', '.join(versions)}")
    lines = [f"| Measured on Rune {versions[0]} | " + " | ".join(system for _, system, _ in columns) + " |",
             "| --- |" + " --- |" * len(columns)]
    for index, (label, *_) in enumerate(ROWS):
        lines.append(f"| {label} | " + " | ".join(cells[index] for _, _, cells in columns) + " |")
    return "\n".join(lines) + f"\n\n{AFTER}\n"


def fill(readme, text):
    before, begin, rest = readme.partition(f"{BEGIN}\n")
    _, end, after = rest.partition(END)
    if not begin or not end:
        refuse(f"README.md has no `{BEGIN}` and `{END}`")
    return before + begin + (f"\n{text}\n" if text else "") + end + after


def main():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("files", nargs="*")
    parser.add_argument("--clear", action="store_true", help="take the table out again")
    parser.add_argument("--readme", type=Path, default=ROOT / "README.md", help=argparse.SUPPRESS)
    options = parser.parse_args()
    if options.clear == bool(options.files):
        parser.error("name the files of nomodel.py, or --clear")
    readme = options.readme.read_text(encoding="utf-8")
    options.readme.write_text(fill(readme, table(options.files) if options.files else ""), encoding="utf-8",
                              newline="\n")


if __name__ == "__main__":
    sys.exit(main())
