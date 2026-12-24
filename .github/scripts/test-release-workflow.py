"""Checks .github/workflows/release.yml: its shape as text, and what its last job
makes of a set of archives, with a stand-in for `gh`.

Standard library only, so it runs before anything is built. Prints `ok` when
every rule holds and exits 1 naming the first one that does not. The second part
needs bash and sha256sum, so it is left out on Windows.
"""

import hashlib
import json
import os
import pathlib
import re
import shutil
import subprocess
import sys
import tarfile
import tempfile
import textwrap

ROOT = pathlib.Path(__file__).resolve().parents[2]
WORKFLOW = (ROOT / ".github/workflows/release.yml").read_text()


def job(name):
    """The text of one job, from its key to the next job's key."""
    found = re.search(rf"^  {re.escape(name)}:\n(.*?)(?=^  [a-z][a-z-]*:\n|\Z)", WORKFLOW, re.S | re.M)
    if not found:
        fail(f"release.yml has no `{name}` job")
    return found.group(1)


def fail(message):
    print(f"release workflow: {message}")
    sys.exit(1)


def check():
    if not WORKFLOW.startswith("name: release\n"):
        fail("the workflow is not named release")
    for name in ("macos", "linux-static", "windows"):
        if "    needs: ready\n" not in job(name):
            fail(f"{name} is built before the page and the changelog were checked")
    ready = job("ready")
    for command in ("scripts/front_page.py --released", ".github/scripts/release-notes.py --check"):
        if command not in ready:
            fail(f"the ready job does not run {command}")
    publish = job("publish")
    if "needs: [macos, linux-static, windows]" not in publish:
        fail("publish does not need every build job")
    if "if: inputs.channel == 'stable'" not in publish:
        fail("publish runs for a channel other than stable")
    create = [line for line in publish.splitlines() if "gh release create" in line]
    if not create or not all("--draft" in line for line in create):
        fail("a release is created without --draft")
    if "is already published; bump the version before releasing again" not in publish:
        fail("publish does not refuse a published version")
    if "x86_64-pc-windows-msvc" not in job("windows"):
        fail("the windows job does not build x86_64-pc-windows-msvc")
    if "sha256sum rune-*.tar.gz rune-*.zip > SHA256SUMS" not in publish:
        fail("publish does not write SHA256SUMS")
    attest = publish.find("actions/attest-build-provenance@v2")
    upload = publish.find("gh release upload")
    if attest < 0 or upload < 0 or attest > upload:
        fail("the provenance attestation does not come before the upload")
    notarise = re.search(r"- name: Notarise the signed binary\n\s+if: (.*)\n", job("macos"))
    if not notarise:
        fail("the macos job does not notarise")
    for secret in ("APPLE_NOTARY_KEY_P8", "APPLE_NOTARY_KEY_ID", "APPLE_NOTARY_ISSUER_ID"):
        if f"env.{secret} != ''" not in notarise.group(1):
            fail(f"notarisation is not guarded by {secret}")
        if re.search(rf"echo[^\n]*\${{?{secret}", WORKFLOW):
            fail(f"{secret} is printed")
    for permission in ("id-token: write", "attestations: write"):
        if permission not in publish:
            fail(f"publish lacks `{permission}`")


def step(name):
    """The shell script of one step of the publish job."""
    found = re.search(rf"^      - name: {re.escape(name)}\n(.*?)(?=^      - |\Z)", job("publish"), re.S | re.M)
    if not found or "        run: |\n" not in found.group(1):
        fail(f"publish has no step `{name}`")
    return textwrap.dedent(found.group(1).split("        run: |\n", 1)[1])


VERSION = "9.9.9"
TARGETS = {
    "macos-aarch64-apple-darwin": "tar.gz",
    "macos-x86_64-apple-darwin": "tar.gz",
    "linux-aarch64-unknown-linux-musl": "tar.gz",
    "linux-x86_64-unknown-linux-musl": "tar.gz",
    "windows-x86_64-pc-windows-msvc": "zip",
}
GH = """#!/bin/sh
case "$1 $2" in
    "release view") exit 1 ;;
    "release create") printf '%s\\n' "$@" > created ;;
    *) exit 9 ;;
esac
"""


def publish():
    """Runs the steps of the publish job that need no account, on made-up archives."""
    if os.name == "nt" or not shutil.which("bash") or not shutil.which("sha256sum"):
        print("skipped what the publish job makes: it needs bash and sha256sum")
        return
    with tempfile.TemporaryDirectory(prefix="rune-release-test-") as directory:
        root = pathlib.Path(directory)
        shutil.copytree(ROOT / "packaging", root / "packaging")
        (root / ".github/scripts").mkdir(parents=True)
        shutil.copy(ROOT / ".github/scripts/release-notes.py", root / ".github/scripts")
        (root / "CHANGELOG.md").write_text(
            f"# Changelog\n\n## Unreleased\n\n## {VERSION}\n\nWhat is new.\n\n### Added\n\n- A thing.\n\n## 0.0.1\n\nOld.\n")
        for leg, extension in TARGETS.items():
            target = leg.split("-", 1)[1]
            folder = root / "dist" / f"rune-{leg}"
            folder.mkdir(parents=True)
            archive = folder / f"rune-{VERSION}-{target}.{extension}"
            archive.write_text(target)
            digest = hashlib.sha256(archive.read_bytes()).hexdigest()
            (folder / f"{archive.name}.sha256").write_text(f"{digest}  {archive.name}\n")
            (folder / "manifest.json").write_text(json.dumps({"target": target, "binary": {"bytes": 8000000}}))
        (root / "bin").mkdir()
        (root / "bin/gh").write_text(GH)
        (root / "bin/gh").chmod(0o755)
        environment = {"PATH": f"{root / 'bin'}:{os.environ['PATH']}", "HOME": directory, "CERTIFICATE_P12": "",
                       "APPLE_NOTARY_KEY_P8": "", "APPLE_NOTARY_KEY_ID": "", "APPLE_NOTARY_ISSUER_ID": ""}
        for name in ("Gather the release files and write SHA256SUMS", "Write the package files of this release",
                     "Publish a draft release from what this run produced"):
            ran = subprocess.run(["bash", "-c", step(name)], cwd=root, env=environment, capture_output=True, text=True)
            if ran.returncode != 0:
                fail(f"the step `{name}` failed:\n{ran.stdout}{ran.stderr}")
        created = (root / "created").read_text().splitlines()
        if "release/package-manifests.tar.gz" not in created or "--draft" not in created:
            fail(f"the release does not carry the package files: {created}")
        with tarfile.open(root / "release/package-manifests.tar.gz") as packages:
            names = {pathlib.PurePosixPath(name).as_posix() for name in packages.getnames()}
            entry = json.load(packages.extractfile("./acp/rune/agent.json"))
        for name in ("acp/rune/icon.svg", "scoop/rune.json", "winget/AadiXC0DE.Rune.yaml", "npm/bin/download.mjs"):
            if name not in names:
                fail(f"package-manifests.tar.gz has no {name}: {sorted(names)}")
        if entry["version"] != VERSION or len(entry["distribution"]["binary"]) != 7:
            fail(f"the agent list entry is not of this release: {entry}")
        notes = (root / "notes.md").read_text()
        if not notes.startswith("What is new.\n") or "Old." in notes or "A thing." in notes:
            fail(f"the release text does not begin with what is new:\n{notes}")
        if "not signed by Apple" not in notes.strip().split("\n\n")[-1]:
            fail(f"the signing note is not last:\n{notes}")
        if notes.count("8000000 bytes") != len(TARGETS):
            fail(f"the release text does not give the size of each binary:\n{notes}")

        # Nothing to say about the version stops the release.
        (root / "CHANGELOG.md").write_text(f"## {VERSION}\n\n### Added\n\n- A thing.\n")
        ran = subprocess.run([sys.executable, ".github/scripts/release-notes.py", "--check", VERSION],
                             cwd=root, capture_output=True, text=True)
        if ran.returncode == 0 or "write what is new in 9.9.9" not in ran.stderr:
            fail("a version nobody described would be released")


check()
publish()
print("ok")
