"""Tests for check_network_hosts.py, run against a temporary tree.

    python3 -m unittest discover -s scripts -p 'test_check_network_hosts.py'
"""

from __future__ import annotations

import contextlib
import io
import pathlib
import sys
import tempfile
import unittest

sys.path.insert(0, str(pathlib.Path(__file__).resolve().parent))

import check_network_hosts as check  # noqa: E402

LIBRARY = """\
//! See <https://docs.cited.org/reference>.
const API: &str = "https://api.real.org/v1";
const LOCAL: &str = "http://127.0.0.1:11434/v1";
const PROXY: &str = "http://user:secret@proxy.real.org:8080";
// const OLD: &str = "https://commented.org";
const PLACEHOLDER: &str = "as in `https://host/v1`";
#[cfg(test)]
mod split_tests;
const LATER: &str = "https://after.declaration.org";

#[cfg(test)]
mod tests {
    const FIXTURE: &str = "https://fixture.only.org";
}
"""


class CheckNetworkHosts(unittest.TestCase):
    def setUp(self) -> None:
        self.dir = tempfile.TemporaryDirectory()
        self.root = pathlib.Path(self.dir.name)
        self.write("crates/a/src/lib.rs", LIBRARY)
        self.write("crates/a/src/split_tests.rs", 'const T: &str = "https://split.org";\n')
        self.write("crates/a/tests/egress.rs", 'const T: &str = "https://integration.org";\n')
        self.write(
            "crates/b/src/lib.rs",
            'const A: &str = "https://a.test/";\n'
            'const B: &str = "https://api.example.com/";\n'
            'const C: &str = "https://model.invalid/v1";\n'
            'const D: &str = "http://localhost:1";\n',
        )

    def tearDown(self) -> None:
        self.dir.cleanup()

    def write(self, relative: str, text: str) -> None:
        path = self.root / relative
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text(text, encoding="utf-8")

    def run_main(self) -> tuple[int, str, str]:
        out, err = io.StringIO(), io.StringIO()
        with contextlib.redirect_stdout(out), contextlib.redirect_stderr(err):
            code = check.main(["--root", str(self.root)])
        return code, out.getvalue(), err.getvalue()

    def test_only_non_test_destinations_are_found(self) -> None:
        hosts = check.source_hosts(self.root)
        self.assertEqual(
            sorted(hosts),
            ["after.declaration.org", "api.real.org", "proxy.real.org"],
        )
        self.assertEqual(hosts["api.real.org"], ["crates/a/src/lib.rs:2"])

    def test_reserved_and_loopback_hosts_are_allowed(self) -> None:
        for host in ["localhost", "127.0.0.1", "a.test", "x.invalid", "example.com", "api.example.org"]:
            self.assertTrue(check.allowed(host), host)
        for host in ["api.real.org", "example.com.evil.org", "notexample.com"]:
            self.assertFalse(check.allowed(host), host)

    def test_a_mention_must_be_the_whole_name(self) -> None:
        page = "Requests go to `api.real.org`. Not www.proxy.real.org.cn here."
        self.assertTrue(check.mentioned("api.real.org", page))
        self.assertFalse(check.mentioned("real.org", page))
        self.assertFalse(check.mentioned("proxy.real.org", page))

    def test_a_missing_host_fails_and_is_named(self) -> None:
        self.write("site/pages/network.md", "# Network\n\n`api.real.org` and `proxy.real.org`.\n")
        code, out, err = self.run_main()
        self.assertEqual(code, 1)
        self.assertEqual(out, "")
        self.assertIn("after.declaration.org: crates/a/src/lib.rs:9", err)
        self.assertNotIn("api.real.org:", err)

    def test_a_complete_page_passes(self) -> None:
        self.write(
            "site/pages/network.md",
            "# Network\n\napi.real.org, proxy.real.org and after.declaration.org.\n",
        )
        code, out, _ = self.run_main()
        self.assertEqual(code, 0)
        self.assertIn("3 hosts in source", out)

    def test_a_missing_page_fails(self) -> None:
        code, _, err = self.run_main()
        self.assertEqual(code, 1)
        self.assertIn("could not read site/pages/network.md", err)


if __name__ == "__main__":
    unittest.main()
