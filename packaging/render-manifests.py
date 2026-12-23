"""Writes the Scoop, winget, npm and editor agent list manifests of one release.

    python3 packaging/render-manifests.py VERSION SHA256SUMS OUT_DIR
    python3 packaging/render-manifests.py --self-test

Standard library only. The release assets and their digests come from the
release's SHA256SUMS, so nothing here is downloaded. Publishing the output is
left to the owner.
"""

import filecmp
import json
import pathlib
import re
import shutil
import sys
import tempfile

HERE = pathlib.Path(__file__).resolve().parent
REPOSITORY = "https://github.com/AadiXC0DE/Rune"
WEBSITE = "https://rune.heyaadi.com"
DESCRIPTION = "Coding agent for the terminal, editors and CI. Any model provider, no account."
LICENSE = "Apache-2.0"
WINDOWS_TARGET = "x86_64-pc-windows-msvc"
WINGET_ID = "AadiXC0DE.Rune"
WINGET_SCHEMA = "1.6.0"


def digests(sums_text):
    """Each asset name in SHA256SUMS with its digest."""
    found = {}
    for line in sums_text.splitlines():
        fields = line.split()
        if len(fields) == 2:
            found[fields[1].lstrip("*")] = fields[0].lower()
    return found


def windows_asset(version, sums):
    name = f"rune-{version}-{WINDOWS_TARGET}.zip"
    if name not in sums:
        raise SystemExit(f"render-manifests: SHA256SUMS has no line for {name}")
    url = f"{REPOSITORY}/releases/download/v{version}/{name}"
    return url, sums[name]


def scoop(version, url, digest):
    manifest = {
        "version": version,
        "description": DESCRIPTION,
        "homepage": WEBSITE,
        "license": LICENSE,
        "architecture": {"64bit": {"url": url, "hash": digest}},
        "bin": "rune.exe",
        "checkver": {"github": REPOSITORY},
        "autoupdate": {
            "architecture": {
                "64bit": {
                    "url": f"{REPOSITORY}/releases/download/v$version/rune-$version-{WINDOWS_TARGET}.zip"
                }
            }
        },
    }
    return json.dumps(manifest, indent=4) + "\n"


def winget(version, url, digest):
    header = f"# yaml-language-server: $schema=https://aka.ms/winget-manifest.{{kind}}.{WINGET_SCHEMA}.schema.json\n"
    common = f"PackageIdentifier: {WINGET_ID}\nPackageVersion: {version}\n"
    return {
        f"{WINGET_ID}.yaml": header.format(kind="version") + common
        + f"DefaultLocale: en-US\nManifestType: version\nManifestVersion: {WINGET_SCHEMA}\n",
        f"{WINGET_ID}.installer.yaml": header.format(kind="installer") + common
        + "InstallerType: zip\nNestedInstallerType: portable\nNestedInstallerFiles:\n"
        + "  - RelativeFilePath: rune.exe\n    PortableCommandAlias: rune\n"
        + f"Installers:\n  - Architecture: x64\n    InstallerUrl: {url}\n"
        + f"    InstallerSha256: {digest.upper()}\n"
        + f"ManifestType: installer\nManifestVersion: {WINGET_SCHEMA}\n",
        f"{WINGET_ID}.locale.en-US.yaml": header.format(kind="defaultLocale") + common
        + f"PackageLocale: en-US\nPublisher: AadiXC0DE\nPackageName: Rune\nPackageUrl: {WEBSITE}\n"
        + f"License: {LICENSE}\nShortDescription: {DESCRIPTION}\n"
        + f"ManifestType: defaultLocale\nManifestVersion: {WINGET_SCHEMA}\n",
    }


# The editor agent list names platforms its own way; each maps to the release
# archive that runs there. The Linux archives are static, so the glibc and musl
# entries share one.
AGENT_TARGETS = [
    ("darwin-aarch64", "aarch64-apple-darwin", "tar.gz", "./rune"),
    ("darwin-x86_64", "x86_64-apple-darwin", "tar.gz", "./rune"),
    ("linux-aarch64", "aarch64-unknown-linux-musl", "tar.gz", "./rune"),
    ("linux-aarch64-musl", "aarch64-unknown-linux-musl", "tar.gz", "./rune"),
    ("linux-x86_64", "x86_64-unknown-linux-musl", "tar.gz", "./rune"),
    ("linux-x86_64-musl", "x86_64-unknown-linux-musl", "tar.gz", "./rune"),
    ("windows-x86_64", WINDOWS_TARGET, "zip", "./rune.exe"),
]


def agent_entry(version, sums):
    """The entry for the editor agent list: every platform the release built."""
    binary = {}
    for platform, target, extension, command in AGENT_TARGETS:
        name = f"rune-{version}-{target}.{extension}"
        if name not in sums:
            continue
        binary[platform] = {
            "archive": f"{REPOSITORY}/releases/download/v{version}/{name}",
            "cmd": command,
            "args": ["acp"],
            "sha256": sums[name],
        }
    if not binary:
        raise SystemExit("render-manifests: SHA256SUMS names no archive for the agent list")
    entry = {
        "id": "rune",
        "name": "Rune",
        "version": version,
        "description": DESCRIPTION,
        "repository": REPOSITORY,
        "website": WEBSITE,
        "authors": ["AadiXC0DE"],
        "license": LICENSE,
        "license_url": f"{REPOSITORY}/blob/main/LICENSE",
        "distribution": {"binary": binary},
    }
    return json.dumps(entry, indent=2) + "\n"


def write(path, text):
    """Writes text with LF line ends on every platform, so output is byte-stable."""
    path.write_text(text, encoding="utf-8", newline="\n")


def npm(version, out):
    package = json.loads((HERE / "npm" / "package.json").read_text(encoding="utf-8"))
    package["version"] = version
    (out / "bin").mkdir(parents=True)
    write(out / "package.json", json.dumps(package, indent=2) + "\n")
    # Every file the package lists is shipped, so the two cannot drift apart.
    for listed in package.get("files", []):
        source = HERE / "npm" / listed
        (out / listed).parent.mkdir(parents=True, exist_ok=True)
        shutil.copyfile(source, out / listed)
    (out / "bin" / "rune.js").chmod(0o755)


def render(version, sums_text, out):
    version = version.lstrip("v")
    url, digest = windows_asset(version, digests(sums_text))
    (out / "scoop").mkdir(parents=True)
    write(out / "scoop" / "rune.json", scoop(version, url, digest))
    (out / "winget").mkdir()
    for name, text in winget(version, url, digest).items():
        write(out / "winget" / name, text)
    npm(version, out / "npm")
    agent = out / "acp" / "rune"
    agent.mkdir(parents=True)
    write(agent / "agent.json", agent_entry(version, digests(sums_text)))
    shutil.copyfile(HERE / "acp" / "icon.svg", agent / "icon.svg")


def differing(left, right):
    """The first file that differs between two trees, by relative path."""
    comparison = filecmp.dircmp(left, right)
    for name in comparison.left_only + comparison.right_only + comparison.diff_files:
        return name
    for name in comparison.common_files:
        if (left / name).read_bytes() != (right / name).read_bytes():
            return name
    for name in comparison.common_dirs:
        found = differing(left / name, right / name)
        if found:
            return f"{name}/{found}"
    return None


def agent_entry_problems(entry):
    """What the agent list's agent.schema.json would refuse in an entry."""
    problems = [
        f"no {key}"
        for key in ("id", "name", "version", "description", "distribution", "license_url")
        if not entry.get(key)
    ]
    for key, pattern in (("id", r"[a-z][a-z0-9-]*"), ("version", r"[0-9]+\.[0-9]+\.[0-9]+")):
        if not re.fullmatch(pattern, str(entry.get(key))):
            problems.append(f"{key} is {entry.get(key)}")
    platforms = {f"{system}-{cpu}" for system in ("darwin", "linux", "windows") for cpu in ("aarch64", "x86_64")}
    platforms |= {"linux-aarch64-musl", "linux-x86_64-musl"}
    for platform, target in entry.get("distribution", {}).get("binary", {}).items():
        if platform not in platforms:
            problems.append(f"platform {platform}")
        if not target.get("archive") or not target.get("cmd") or set(target) - {"archive", "cmd", "args", "sha256", "env"}:
            problems.append(f"the fields of {platform}")
        if not re.fullmatch(r"[a-fA-F0-9]{64}", target.get("sha256", "")):
            problems.append(f"the digest of {platform}")
    return problems


def self_test():
    fixtures = HERE / "fixtures"
    with tempfile.TemporaryDirectory() as directory:
        out = pathlib.Path(directory) / "out"
        render("v1.2.3", (fixtures / "SHA256SUMS").read_text(), out)
        found = differing(out, fixtures / "expected")
        if found:
            raise SystemExit(f"render-manifests: {found} differs from packaging/fixtures/expected")
        entry = json.loads((out / "acp" / "rune" / "agent.json").read_text(encoding="utf-8"))
        problems = agent_entry_problems(entry)
        if problems:
            raise SystemExit(f"render-manifests: the agent list would refuse the entry: {', '.join(problems)}")
    print("ok")


def main():
    arguments = sys.argv[1:]
    if arguments == ["--self-test"]:
        self_test()
        return
    if len(arguments) != 3:
        raise SystemExit(__doc__)
    version, sums_path, out = arguments
    out = pathlib.Path(out)
    if out.exists() and any(out.iterdir()):
        raise SystemExit(f"render-manifests: {out} is not empty")
    out.mkdir(parents=True, exist_ok=True)
    render(version, pathlib.Path(sums_path).read_text(), out)


main()
