#!/usr/bin/env python3
"""Fails when Rust source names a host that site/pages/network.md does not.

The page lists every network destination Rune can contact. This check scans
`crates/**/*.rs` for `http://` and `https://` literals and reports each host
that the page never mentions, so a new destination cannot ship unlisted.

Test code is skipped: files under a `tests/` or `benches/` directory, files
named `tests.rs` or `*_tests.rs`, everything after a `#[cfg(test)]` module
starts (Rust keeps that module last in a file), and `//` comment lines, which
cite documentation rather than contact anything. Hosts that are never real
destinations (loopback, reserved test names, placeholders) are allowed.

    python3 scripts/check_network_hosts.py [--root <repository>]
"""

from __future__ import annotations

import argparse
import pathlib
import re
import sys

PAGE = pathlib.Path("site") / "pages" / "network.md"

# The host of a URL literal, after any `user:secret@` part.
URL = re.compile(r"\bhttps?://(?:[^\s/@\"'`<>]*@)?([A-Za-z0-9.-]+)")

# An inline test module starts here; the source after it is test code. A
# declaration such as `mod output_tests;` names another file and ends nothing.
TEST_MODULE = re.compile(r"^\s*(pub(\([a-z]+\))?\s+)?mod\s+\w+\s*\{")

SKIPPED_DIRECTORIES = {"tests", "benches", "target"}

# Hosts that name no real destination.
ALLOWED = {
    # Loopback and the unspecified address: this machine, not the network.
    "localhost",
    "127.0.0.1",
    "0.0.0.0",
    # Placeholder in help text such as "as in `https://host/v1`".
    "host",
    # The example of a server in one's own network, in a hint about addresses.
    "192.168.1.20",
}

# Reserved names (RFC 2606 and RFC 6761) that never resolve to a real service.
RESERVED_SUFFIXES = (".test", ".invalid", ".example", ".localhost")
RESERVED_DOMAINS = ("example.com", "example.org", "example.net")


def allowed(host: str) -> bool:
    """Whether `host` is loopback, reserved for tests, or a placeholder."""
    if host in ALLOWED or host.endswith(RESERVED_SUFFIXES):
        return True
    if host in {"test", "invalid", "example"}:
        return True
    return any(host == domain or host.endswith("." + domain) for domain in RESERVED_DOMAINS)


def test_file(path: pathlib.Path) -> bool:
    """Whether `path` holds only test code by its location or name."""
    if SKIPPED_DIRECTORIES.intersection(path.parts[:-1]):
        return True
    return path.name == "tests.rs" or path.name.endswith("_tests.rs")


def hosts_in(text: str) -> list[tuple[int, str]]:
    """Each non-test host literal in one Rust file, with its line number."""
    found = []
    lines = text.splitlines()
    for index, line in enumerate(lines):
        stripped = line.strip()
        if stripped.startswith("#[cfg(test)]"):
            following = lines[index + 1] if index + 1 < len(lines) else ""
            if TEST_MODULE.match(following):
                break
        if stripped.startswith("//"):
            continue
        for match in URL.finditer(line):
            host = match.group(1).strip(".").lower()
            if host and not allowed(host):
                found.append((index + 1, host))
    return found


def source_hosts(root: pathlib.Path) -> dict[str, list[str]]:
    """Every non-test host under `root/crates`, with where each appears."""
    hosts: dict[str, list[str]] = {}
    crates = root / "crates"
    for path in sorted(crates.rglob("*.rs")):
        relative = path.relative_to(root)
        if test_file(relative):
            continue
        text = path.read_text(encoding="utf-8", errors="replace")
        for line, host in hosts_in(text):
            hosts.setdefault(host, []).append(f"{relative.as_posix()}:{line}")
    return hosts


def mentioned(host: str, page: str) -> bool:
    """Whether `page` names `host` as a whole name, not inside a longer one."""
    pattern = r"(?<![A-Za-z0-9.-])" + re.escape(host) + r"(?![A-Za-z0-9-]|\.[A-Za-z0-9])"
    return re.search(pattern, page, re.IGNORECASE) is not None


def missing(hosts: dict[str, list[str]], page: str) -> dict[str, list[str]]:
    """The hosts `page` does not mention."""
    return {host: places for host, places in hosts.items() if not mentioned(host, page)}


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument(
        "--root",
        type=pathlib.Path,
        default=pathlib.Path(__file__).resolve().parent.parent,
        help="repository root (default: the parent of this script's directory)",
    )
    args = parser.parse_args(argv)
    page_path = args.root / PAGE
    try:
        page = page_path.read_text(encoding="utf-8")
    except OSError as err:
        print(f"could not read {PAGE.as_posix()}: {err}", file=sys.stderr)
        return 1
    hosts = source_hosts(args.root)
    absent = missing(hosts, page)
    if absent:
        print(f"hosts in source that {PAGE.as_posix()} does not mention:", file=sys.stderr)
        for host in sorted(absent):
            print(f"  {host}: {', '.join(absent[host])}", file=sys.stderr)
        print(
            "list each one on the page with when it is contacted and what is sent, "
            "or add a test-only host to ALLOWED with the reason",
            file=sys.stderr,
        )
        return 1
    print(f"{len(hosts)} hosts in source, all listed in {PAGE.as_posix()}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
