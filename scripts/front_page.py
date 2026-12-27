#!/usr/bin/env python3
"""Holds the README and the site to what the program does.

    python3 scripts/front_page.py BINARY
        asks BINARY about every command, session command and setting the README and the
        site name, and about the model and the release the GitHub action's examples name.
        Lists what it does not know and exits 1 when there is any.
    python3 scripts/front_page.py --latest
        installs the latest release into a temporary folder and lists what the pages
        promise that it does not do. While that is not nothing, the README and the site
        have to say so in one line; exits 1 when the line is missing or names another
        release.
    python3 scripts/front_page.py --next VERSION
        puts that line in, naming VERSION as the one the installer gives.
    python3 scripts/front_page.py --release VERSION
        takes the line out and lets the action's examples name VERSION. Run
        `cargo xtask site` afterwards, for the documentation pages.
    python3 scripts/front_page.py --released VERSION
        checks that this was done; the release workflow runs it before it builds.

Standard library only. BINARY runs in an empty home folder and contacts nothing.
"""

import argparse
import html
import json
import os
import re
import shlex
import subprocess
import sys
import tempfile
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
REPOSITORY = "https://github.com/AadiXC0DE/Rune"
BEGIN, END = "<!-- next version -->", "<!-- /next version -->"
SENTENCE = "This page describes the next version. For the one the installer gives you, read the "
# Where the line goes: after the first line that starts with the text, in the page's own markup.
PLACES = {
    "README.md": ("[![License]", "\n{begin}\n> {sentence}[README of v{version}]({url}).\n{end}\n"),
    "site/index.html": (
        '        <p class="sr" aria-live="polite" id="copy-status">',
        '        {begin}<p class="fineprint">{sentence}<a href="{url}">README of v{version}</a>.</p>{end}\n',
    ),
}
ACTION = ("packaging/github-action/README.md", "packaging/github-action/examples/issue-to-pr.yml",
          "packaging/github-action/examples/review.yml")
# Other texts a person meets early, with commands to type.
OTHERS = ("examples/first-fix/README.md", "CONTRIBUTING.md", ".github/ISSUE_TEMPLATE/bug.yml",
          ".github/ISSUE_TEMPLATE/provider.yml")
# Settings of a table such as `[providers.openrouter]` or `[[hooks]]`, which the reference does not
# list.
IN_A_TABLE = {"data_policy", "event", "name"}
PIN = re.compile(r"(AadiXC0DE/Rune/packaging/github-action@|^`@)([^\s`]+)", re.M)
VERSION = re.compile(r"\d+\.\d+\.\d+")


def read(root, path):
    return (root / path).read_text(encoding="utf-8")


def write(root, path, text):
    (root / path).write_text(text, encoding="utf-8", newline="\n")


# --- what the pages name -----------------------------------------------------


def without_comment(line):
    return re.sub(r"\s+#\s.*$", "", line).strip()


def named_in_markdown(text):
    """Every code span and every line of a fenced block."""
    fenced = re.findall(r"^```\w*\n(.*?)^```", text, re.S | re.M)
    rest = re.sub(r"^```\w*\n.*?^```", "", text, flags=re.S | re.M)
    # A span may be wrapped over two lines.
    spans = [" ".join(span.split()) for span in re.findall(r"`([^`]+)`", rest)]
    return [without_comment(line) for block in fenced for line in block.splitlines()] + spans


def named_in_html(text):
    spans = re.findall(r"<code[^>]*>([^<]*)</code>", text)
    spans += re.findall(r'<span class="cmd">\$ ([^<]*)</span>', text)
    spans += re.findall(r'<span class="key">(/[^<]*)</span>', text)
    return [html.unescape(span).strip() for span in spans]


def named(root):
    """What each page names, as (page, text), without repeats."""
    found = [("README.md", text) for text in named_in_markdown(read(root, "README.md"))]
    found += [("site/index.html", text) for text in named_in_html(read(root, "site/index.html"))]
    for page in OTHERS:
        found += [(page, text) for text in named_in_markdown(read(root, page))]
    for page in sorted((root / "site/pages").glob("*.md")):
        found += [(f"site/pages/{page.name}", text) for text in named_in_markdown(page.read_text(encoding="utf-8"))]
    return list(dict.fromkeys(found))


def configuration_names(root):
    """The names of the site's configuration page: settings, their variables, limits."""
    page = read(root, "site/docs/configuration.html")
    rows = re.findall(r"<tr><td><code>([^<]+)</code></td>(.*?)</tr>", page)
    limits = page.partition(">Limits</a></h2>")[2]
    names = {"setting": [], "limit": [], "variable": []}
    for name, cells in rows:
        kind = "limit" if f"<tr><td><code>{name}</code>" in limits else "setting"
        names[kind].append(name)
        names["variable"] += re.findall(r"<code>(RUNE_[A-Z_]+)</code>", cells) if kind == "setting" else []
    if not names["setting"] or not names["limit"]:
        raise SystemExit("front_page: site/docs/configuration.html lists no settings or no limits")
    return names


# --- the program that is asked -----------------------------------------------


def listed_in_help(text):
    """The session commands `/help` lists, by name, with their usage.

    They are set in by two columns; up to 0.2.1 they stood at the edge, the first behind
    an erased screen. The latest release may be one of those.
    """
    listed = {}
    for name, usage in re.findall(r"(?:^|\x1b\[J)(?: {2})?/([a-z-]+)(.*?)(?: {2,}|$)", text, re.M):
        # The first steps name some commands once more, without what can follow them.
        listed[name] = usage or listed.get(name, "")
    return listed


class Program:
    """A rune binary, run in an empty home folder."""

    def __init__(self, path, home):
        self.path = str(Path(path).resolve())
        self.home = Path(home)
        self.reference = json.loads(self.run("reference", "--json").stdout)
        self.commands = {}
        for command in self.reference["commands"]:
            for name in [command["name"]] + [alias["name"] for alias in command["aliases"]]:
                self.commands[name] = command
        self.settings = {setting["key"]: setting for setting in self.reference["settings"]}
        self.limits = {limit["name"] for limit in self.reference["limits"]}
        self.presets = {preset["name"]: preset for preset in self.reference["presets"]}
        self.session = self.session_commands()

    def run(self, *arguments, typed=None, **environment):
        home = str(self.home)
        kept = {name: os.environ[name] for name in ("SystemRoot", "windir", "TMPDIR") if name in os.environ}
        folders = ("HOME", "USERPROFILE", "RUNE_HOME", "XDG_CONFIG_HOME", "XDG_DATA_HOME", "XDG_STATE_HOME",
                   "APPDATA", "LOCALAPPDATA")
        return subprocess.run(
            [self.path, *arguments], input=typed or "", capture_output=True, text=True, encoding="utf-8",
            errors="replace", timeout=120, cwd=home,
            env={**kept, **{name: home for name in folders}, "RUNE_OFFLINE": "true", **environment},
        )

    def session_commands(self):
        """What `/help` lists in a session, by name, with its usage."""
        # An endpoint nobody listens at: the session opens and is asked for nothing else.
        ran = self.run(typed="/help\n/quit\n", RUNE_PROVIDER="chat_completions", RUNE_MODEL="none",
                       RUNE_BASE_URL="http://127.0.0.1:9/v1", RUNE_API_KEY_ENV="RUNE_PAGE_KEY", RUNE_PAGE_KEY="none")
        listed = listed_in_help(ran.stdout)
        if not listed:
            raise SystemExit(f"front_page: /help listed nothing:\n{ran.stdout}{ran.stderr}")
        return listed

    def takes_a_prompt(self):
        """Whether text alone starts a session: without a provider that is what is missing."""
        said = self.run("fix the failing test").stderr
        return "is not a command" not in said

    def objection(self, text):
        """Why the program does not do what `text` says, or None."""
        if re.match(r"rune(\s|$)", text):
            return self.command_objection(text)
        session = re.fullmatch(r"/([a-z][a-z-]*)((?:\s.*)?)", text)
        if session:
            return self.session_objection(*session.groups())
        setting = re.fullmatch(r'([a-z][a-z_]*) = (?:true|false|\d+|"[^"]*")', text)
        if setting and setting[1] not in {*self.settings, *self.limits, *IN_A_TABLE}:
            return f"`{setting[1]}` is not a setting"
        return None

    def command_objection(self, text):
        words = shlex.split(re.split(r"\s(?:&&|\|\|?|>|<\s)", text.replace("...", ""))[0])[1:]
        flags_everywhere = {flag["name"] for flag in self.reference["global_flags"]}
        name = next((word for word in words if not word.startswith("-")), None)
        command = self.commands.get(name) if name else None
        allowed = set(flags_everywhere) | {"--help", "--version"}
        if command:
            allowed |= {flag["name"] for flag in command["flags"]} | set(re.findall(r"--[a-z-]+", command["usage"]))
        for word in words:
            if word == "--":
                break
            if word.startswith("--") and word.split("=")[0] not in allowed:
                return f"`{word.split('=')[0]}` is not a flag of `rune{' ' + name if command else ''}`"
        if name and not command:
            if " " in name:
                return None if self.takes_a_prompt() else "text alone does not start a session"
            # The value of a flag before the command, as in `rune --model ID`.
            if words[0].startswith("-"):
                return None
            return f"`{name}` is not a command"
        if command and command["name"] == "connect":
            chosen = words[words.index(name) + 1:][:1]
            if chosen and re.fullmatch(r"[a-z-]+", chosen[0]) and not chosen[0].startswith("-") \
                    and chosen[0] not in self.presets and chosen[0] not in command["usage"]:
                return f"`{chosen[0]}` is not a provider"
        return None

    def session_objection(self, name, rest):
        if name not in self.session:
            return f"`/{name}` is not a session command"
        for flag in re.findall(r"--[a-z-]+", rest):
            if flag not in self.session[name]:
                return f"`{flag}` is not a flag of `/{name}`"
        return None


def page_problems(root, program):
    """What the pages promise that the program does not do, one line each."""
    problems = []
    for page, text in named(root):
        objection = program.objection(text)
        if objection:
            problems.append(f"{page}: `{text}`: {objection}")
    names = configuration_names(root)
    variables = {setting.get("env") for setting in program.settings.values()}
    known = {"setting": program.settings, "limit": program.limits, "variable": variables}
    for kind, listed in names.items():
        problems += [f"site/docs/configuration.html: `{name}`: is not a {kind}" for name in listed
                     if name not in known[kind]]
    return problems


# --- the GitHub action's examples --------------------------------------------


def action_problems(root, program):
    """Examples of the action that name another model than Rune starts on, or no release."""
    problems = []
    released = re.search(r"^## (\d+\.\d+\.\d+)$", read(root, "CHANGELOG.md"), re.M)[1]
    for path in ACTION:
        text = read(root, path)
        for provider, model in re.findall(r"provider: (\S+)\n\s+model: (\S+)", text):
            current = program.presets.get(provider, {}).get("default_model")
            if model != current:
                problems.append(f"{path}: `model: {model}`: Rune starts on {current} with {provider}")
        pins = [pin for _, pin in PIN.findall(text)]
        problems += [f"{path}: `@{pin}`: the newest release is v{released}" for pin in pins if pin != f"v{released}"]
        if not pins:
            problems.append(f"{path}: names no release of the action")
    return problems


# --- the line ----------------------------------------------------------------


def line_version(root, path):
    """The release the line of a page sends readers to, or None without the line."""
    found = re.search(re.escape(BEGIN) + "(.*?)" + re.escape(END), read(root, path), re.S)
    if not found:
        return None
    version = re.search(r"/blob/v(\d+\.\d+\.\d+)/README\.md", found[1])
    if not version or SENTENCE not in found[1]:
        raise SystemExit(f"front_page: {path} has a line that front_page.py did not write")
    return version[1]


def without_line(text):
    text = re.sub(r"\n" + re.escape(BEGIN) + r"\n.*?" + re.escape(END) + r"\n", "", text, flags=re.S)
    return re.sub(r"[ ]*" + re.escape(BEGIN) + r".*?" + re.escape(END) + r"\n", "", text, flags=re.S)


def put_line(root, version):
    for path, (after, markup) in PLACES.items():
        lines = without_line(read(root, path)).splitlines(keepends=True)
        at = next((index for index, line in enumerate(lines) if line.startswith(after)), None)
        if at is None:
            raise SystemExit(f"front_page: {path} has no line that starts with {after!r}")
        lines.insert(at + 1, markup.format(begin=BEGIN, end=END, sentence=SENTENCE, version=version,
                                           url=f"{REPOSITORY}/blob/v{version}/README.md"))
        write(root, path, "".join(lines))


def release(root, version):
    for path in PLACES:
        write(root, path, without_line(read(root, path)))
    for path in ACTION:
        write(root, path, PIN.sub(rf"\g<1>v{version}", read(root, path)))


def release_problems(root, version):
    """What still keeps the pages from describing `version`, once it is released."""
    remedy = f"run `python3 scripts/front_page.py --release {version}` and `cargo xtask site`"
    problems = [f"{path} says that it describes the next version; {remedy}" for path in PLACES
                if line_version(root, path)]
    if "development version" in read(root, "site/docs/index.html"):
        problems.append(f"site/docs says that it is of the development version; {remedy}")
    problems += [f"{path} does not name v{version} of the action; {remedy}" for path in ACTION
                 if {pin for _, pin in PIN.findall(read(root, path))} != {f"v{version}"}]
    return problems


def line_problems(early, lines, latest, source):
    """What is wrong with the line, given what the pages promise too early.

    `lines` holds the release each page's line names, `source` is the version of this
    tree. A tree whose version is above the latest release is about to be released, so
    its pages describe that version and need no line.
    """
    def order(version):
        return tuple(int(part) for part in version.split("."))

    problems = [f"{path} sends readers to the README of v{version}, but the installer gives v{latest}; "
                f"run `python3 scripts/front_page.py --next {latest}`"
                for path, version in lines.items() if version and version != latest]
    if early and order(source) <= order(latest):
        problems += [f"{path} does not say that it describes the next version; "
                     f"run `python3 scripts/front_page.py --next {latest}` and `cargo xtask site`"
                     for path, version in lines.items() if not version]
    return problems


def install_latest(folder):
    """The latest release, installed into `folder` by the script people use."""
    environment = dict(os.environ, RUNE_INSTALL_DIR=str(folder), RUNE_NO_MODIFY_PATH="1")
    for name in ("RUNE_VERSION", "RUNE_INSTALL_BASE_URL"):
        environment.pop(name, None)
    script = ["powershell", "-NoProfile", "-ExecutionPolicy", "Bypass", "-File", str(ROOT / "scripts/install.ps1")] \
        if os.name == "nt" else ["sh", str(ROOT / "scripts/install.sh")]
    ran = subprocess.run(script, env=environment, capture_output=True, text=True, timeout=600)
    if ran.returncode != 0:
        raise SystemExit(f"front_page: the latest release could not be installed:\n{ran.stdout}{ran.stderr}")
    return folder / ("rune.exe" if os.name == "nt" else "rune")


def source_version(root):
    return re.search(r'pub const VERSION: &str = "([^"]+)"', read(root, "crates/rune/src/version.rs"))[1]


def report(problems):
    for problem in problems:
        print(problem)
    return 1 if problems else 0


def main():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    what = parser.add_mutually_exclusive_group(required=True)
    what.add_argument("binary", nargs="?")
    what.add_argument("--latest", action="store_true")
    for option in ("--next", "--release", "--released"):
        what.add_argument(option, metavar="VERSION")
    parser.add_argument("--root", type=Path, default=ROOT, help=argparse.SUPPRESS)
    options = parser.parse_args()
    root = options.root
    version = (options.next or options.release or options.released or "0.0.0").lstrip("v")
    if not VERSION.fullmatch(version):
        parser.error(f"{version} is not a version such as 0.2.0")
    if options.next:
        put_line(root, version)
        return 0
    if options.release:
        release(root, version)
        return 0
    if options.released:
        return report(release_problems(root, version))
    with tempfile.TemporaryDirectory(prefix="rune-front-page-", ignore_cleanup_errors=True) as folder:
        home = Path(folder) / "home"
        home.mkdir(mode=0o700)
        if options.binary:
            program = Program(options.binary, home)
            return report(page_problems(root, program) + action_problems(root, program))
        program = Program(install_latest(Path(folder) / "bin"), home)
        latest = VERSION.search(program.run("--version").stdout)[0]
        early = page_problems(root, program)
        print(f"{len(early)} things the pages name are not in v{latest}, which the installer gives:")
        report(early)
        return report(line_problems(early, {path: line_version(root, path) for path in PLACES},
                                    latest, source_version(root)))


if __name__ == "__main__":
    sys.exit(main())
