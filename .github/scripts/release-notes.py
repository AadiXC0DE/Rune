"""Prints the text of one release: what is new first, how it was signed last.

    python3 .github/scripts/release-notes.py VERSION [--macos notarised|signed|unsigned] [MANIFEST...]
    python3 .github/scripts/release-notes.py --check VERSION

What is new is the text a person wrote in CHANGELOG.md between the heading of the
version and its first `###`, at most ten lines. Without it there is no release:
`--check` says so before anything is built. The manifests give the size of each
binary. Standard library only.
"""

import argparse
import json
import pathlib
import re
import sys

ROOT = pathlib.Path(__file__).resolve().parents[2]
REPOSITORY = "https://github.com/AadiXC0DE/Rune"
MAX_LINES = 10

UNSIGNED = "The install scripts and Homebrew are not affected."
SIGNING = {
    "notarised": "The macOS files are signed and notarised by Apple. The Windows file is not signed by Microsoft. "
    + UNSIGNED,
    "signed": "The macOS files are signed with this repository's Developer ID certificate, but not notarised by Apple. "
    "The Windows file is not signed by Microsoft. " + UNSIGNED,
    "unsigned": "The macOS and Windows files are not signed by Apple or Microsoft. " + UNSIGNED
    + " macOS refuses a file downloaded in a browser until you allow it in Privacy & Security.",
}


def summary(changelog, version):
    """What a person wrote under the version's heading, or an error that says what is missing."""
    section = re.search(rf"^## {re.escape(version)}\n(.*?)(?=^## |\Z)", changelog, re.S | re.M)
    if not section:
        raise SystemExit(f"release-notes: CHANGELOG.md has no `## {version}`")
    text = re.split(r"^### ", section.group(1), maxsplit=1, flags=re.M)[0].strip()
    lines = len(text.splitlines())
    if not 1 <= lines <= MAX_LINES:
        raise SystemExit(
            f"release-notes: write what is new in {version} under its heading in CHANGELOG.md, "
            f"before the first `###`, in 1 to {MAX_LINES} lines; it has {lines}"
        )
    return text


def render(changelog, version, macos, manifests):
    parts = [
        summary(changelog, version),
        f"Everything that changed: {REPOSITORY}/blob/v{version}/CHANGELOG.md",
        "Update with `rune upgrade` or `brew upgrade aadixc0de/tap/rune`. New here: https://rune.heyaadi.com",
        "Every archive has a SHA-256 sum in `SHA256SUMS` and a record of the build that made it: "
        "`gh attestation verify FILE --repo AadiXC0DE/Rune`.",
    ]
    if manifests:
        sizes = "\n".join(f"- `{one['target']}`: {one['binary']['bytes']} bytes" for one in manifests)
        parts.append(f"Size of each binary:\n\n{sizes}")
    parts.append(SIGNING[macos])
    return "\n\n".join(parts) + "\n"


def main():
    parser = argparse.ArgumentParser(description=__doc__.split("\n\n", maxsplit=1)[0])
    parser.add_argument("version")
    parser.add_argument("--check", action="store_true", help="only check that what is new was written")
    parser.add_argument("--macos", choices=sorted(SIGNING), default="unsigned")
    parser.add_argument("--changelog", default=str(ROOT / "CHANGELOG.md"))
    parser.add_argument("manifests", nargs="*")
    options = parser.parse_intermixed_args()
    version = options.version.lstrip("v")
    changelog = pathlib.Path(options.changelog).read_text(encoding="utf-8")
    if options.check:
        summary(changelog, version)
        return
    manifests = [json.loads(pathlib.Path(path).read_text(encoding="utf-8")) for path in options.manifests]
    sys.stdout.reconfigure(encoding="utf-8", newline="\n")
    sys.stdout.write(render(changelog, version, options.macos, manifests))


main()
