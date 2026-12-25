"""Tasks made from real projects: what such a task needs is fetched once and kept outside this repository.

The folder of an ordinary task holds the whole project in `repo/`. A project of a hundred thousand
lines does not belong here, so its task has a manifest instead, `project` in `task.json`: where the
archive of one commit is, its SHA-256, and the tools and packages it needs. `run.py prepare` fetches
them, checks every byte against its hash, applies the task's small `start.patch` and runs its
`prepare.sh`, the only step with a network. Every run of every agent then begins with a copy of the
same folder, and the kit refuses one that is missing, older than its task or changed since.

The cache is `$BENCH_CACHE`, or `~/.cache/rune-bench`. A task's folder there has three parts:

    start/  the project as an agent finds it, built files and packages included
    deps/   what stays outside the workspace, shown read-only: toolchains, caches of packages
    home/   what a run finds in its home, such as the settings of a package manager
"""

import hashlib
import json
import os
import re
import shutil
import subprocess
import tarfile
import urllib.parse
import urllib.request
import zipfile
from pathlib import Path

NEEDS = ("name", "license", "url", "commit", "sha256", "fixed")
KEYS = set(NEEDS) | {"lines", "downloads", "env", "path"}
FOLDERS = ("start", "deps", "home")
STAMP = "prepared.json"
# The parts of a task that decide what is prepared; its text and its tests may change without it.
INPUTS = ("start.patch", "prepare.sh", "lock")
PREPARE_TIMEOUT_S = 3600


def cache_root():
    return Path(os.environ.get("BENCH_CACHE") or os.path.expanduser("~/.cache/rune-bench")).resolve()


def problem(task):
    """What is wrong with the manifest of a task, or None."""
    spec = task.project
    if not isinstance(spec, dict) or not set(NEEDS) <= set(spec) <= KEYS:
        return "project needs %s and may have %s" % (", ".join(NEEDS), ", ".join(sorted(KEYS - set(NEEDS))))
    for item in [spec, *spec.get("downloads", [])]:
        if not re.fullmatch("[0-9a-f]{64}", str(item.get("sha256"))):
            return "a download needs its SHA-256"
        if urllib.parse.urlsplit(str(item.get("url"))).scheme not in ("https", "file"):
            return "a download needs an https address"
    if spec["commit"] not in spec["url"]:
        return "the address of the archive must name the commit"
    for item in spec.get("downloads", []):
        if not re.fullmatch(r"[\w-]+", str(item.get("to"))):
            return "a download needs a folder name in `to`"
    if (task.dir / "repo").exists():
        return "a task has a project or repo/, not both"
    if not (task.dir / "solution.patch").is_file() or not (task.dir / "other.patch").is_file():
        return "a project needs solution.patch, the real fix, and other.patch, another way to solve it"
    return None


def folder(task):
    return cache_root() / task.name


def env(task, workspace, home):
    """The variables a run of the task has beside the usual ones, and the folders for its PATH."""
    places = {"{deps}": str(folder(task) / "deps"), "{workspace}": str(workspace), "{home}": str(home)}

    def fill(text):
        for name, value in places.items():
            text = text.replace(name, value)
        return text

    return ({name: fill(value) for name, value in task.project.get("env", {}).items()},
            [fill(entry) for entry in task.project.get("path", [])])


def inputs_digest(task):
    """One hash over everything that decides what `prepare` makes."""
    seen = hashlib.sha256(json.dumps(task.project, sort_keys=True).encode())
    for name in INPUTS:
        path = task.dir / name
        files = sorted(p for p in path.rglob("*") if p.is_file()) if path.is_dir() else [path]
        for file in files:
            if file.is_file():
                seen.update(file.relative_to(task.dir).as_posix().encode() + b"\0" + file.read_bytes() + b"\0")
    return seen.hexdigest()


def tree_digest(root):
    """One hash over a folder: names, contents, links and what can be executed."""
    seen = hashlib.sha256()
    for base, dirs, names in os.walk(str(root)):
        links = [d for d in dirs if os.path.islink(os.path.join(base, d))]
        dirs[:] = sorted(set(dirs) - set(links))
        for name in sorted(names + links):
            path = os.path.join(base, name)
            seen.update(os.path.relpath(path, str(root)).encode("utf-8", "surrogateescape") + b"\0")
            if os.path.islink(path):
                seen.update(b"link " + os.readlink(path).encode("utf-8", "surrogateescape"))
            else:
                with open(path, "rb") as file:
                    content = hashlib.sha256(file.read()).digest()
                seen.update((b"x" if os.access(path, os.X_OK) else b"-") + content)
    return seen.hexdigest()


def stale(task, thorough=False):
    """Why a task cannot run yet, or None. `thorough` reads every file of its start state."""
    try:
        stamp = json.loads((folder(task) / STAMP).read_text(encoding="utf-8"))
    except (OSError, ValueError):
        return "it is not prepared"
    if stamp.get("inputs") != inputs_digest(task):
        return "it changed since it was prepared"
    if thorough and stamp.get("start") != tree_digest(folder(task) / "start"):
        return "its start state is not the one that was prepared"
    return None


def start_digest(task):
    return json.loads((folder(task) / STAMP).read_text(encoding="utf-8"))["start"]


def fetch(url, sha256):
    """The file at an address, from the cache when it is there. One with another hash is refused."""
    target = cache_root() / "downloads" / sha256
    if not target.is_file():
        target.parent.mkdir(parents=True, exist_ok=True)
        part = target.with_name("%s.%d.part" % (sha256, os.getpid()))
        with urllib.request.urlopen(urllib.request.Request(url, headers={"User-Agent": "curl"}), timeout=300) as reply, \
                open(str(part), "wb") as out:
            shutil.copyfileobj(reply, out)
        part.replace(target)
    found = hashlib.sha256(target.read_bytes()).hexdigest()
    if found != sha256:
        target.unlink()
        raise RuntimeError("%s has the SHA-256 %s and not %s" % (url, found, sha256))
    return target


def unpack(archive, target, strip):
    """Unpacks a tar file, without its outer folder where `strip` says so, or a zip file such as a
    Python wheel, beside what is already there. Nothing may land outside `target`."""
    target.mkdir(parents=True, exist_ok=True)
    if zipfile.is_zipfile(str(archive)):
        with zipfile.ZipFile(str(archive)) as wheel:
            wheel.extractall(str(target))
        return
    with tarfile.open(str(archive)) as tar:
        for member in tar:
            if strip:
                _, _, member.name = member.name.partition("/")
                if member.islnk():
                    _, _, member.linkname = member.linkname.partition("/")
            if member.name:
                tar.extract(member, str(target), filter="tar")


def prepare(task, place=None, out=subprocess.DEVNULL):
    """Makes the start state of a task. `place(folder, folders)` builds the wall for its script, with
    the network left open; without one the script runs as it is."""
    import kit

    final = folder(task)
    # Beside its final place: what is built may hold the path it was built at.
    shutil.rmtree(str(final), ignore_errors=True)
    for name in FOLDERS:
        (final / name).mkdir(parents=True)
    start, deps, home = (final / name for name in FOLDERS)
    spec = task.project
    unpack(fetch(spec["url"], spec["sha256"]), start, strip=True)
    for item in spec.get("downloads", []):
        unpack(fetch(item["url"], item["sha256"]), deps / item["to"], strip=not item["url"].endswith((".whl", ".zip")))
    if (task.dir / "start.patch").is_file():
        apply_patch(task.dir / "start.patch", start)
    if (task.dir / "lock").is_dir():
        shutil.copytree(str(task.dir / "lock"), str(deps / "lock"))
    script = task.dir / "prepare.sh"
    if script.is_file():
        scratch = final / "scratch"
        scratch.mkdir()
        variables = kit.minimal_env(home, scratch)
        extra, path = env(task, start, home)
        variables.update(extra, DEPS=str(deps), PATH=os.pathsep.join([*path, variables["PATH"]]))
        argv = ["/bin/sh", "-e", "-c", script.read_text(encoding="utf-8")]
        if place is not None:
            wall = place(final, [start, deps, home, scratch])
            variables, argv = wall.environment(variables), wall.command(argv, start, network=True)
        code, _ = kit.run_group(argv, start, variables, out, subprocess.STDOUT, PREPARE_TIMEOUT_S)
        if code != 0:
            raise RuntimeError("prepare.sh ended with exit %s" % code)
        shutil.rmtree(str(scratch), ignore_errors=True)
    (final / STAMP).write_text(json.dumps(
        {"inputs": inputs_digest(task), "start": tree_digest(start)}, indent=2) + "\n", encoding="utf-8")


def apply_patch(patch, folder):
    """`git apply` with nothing of the user's own settings, also where the folder is no repository."""
    done = subprocess.run(
        ["git", "apply", "--whitespace=nowarn", str(patch)], cwd=str(folder), stdout=subprocess.PIPE,
        stderr=subprocess.STDOUT,
        env=dict(os.environ, GIT_CONFIG_GLOBAL=os.devnull, GIT_CONFIG_NOSYSTEM="1",
                 GIT_CEILING_DIRECTORIES=str(Path(folder).parent)))
    if done.returncode:
        raise RuntimeError("%s does not apply: %s" % (Path(patch).name, done.stdout.decode("utf-8", "replace").strip()))
