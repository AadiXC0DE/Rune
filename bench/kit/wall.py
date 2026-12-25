#!/usr/bin/env python3
"""The wall around an agent under test: a container made of Linux namespaces with bubblewrap.

Agents run with every permission granted, so what they can reach is all that keeps them from the
provider's key, from the solutions of the tasks and from the files of whoever runs the benchmark.
Behind the wall an agent sees the system's programs, the toolchains, its own files, and the three
folders of its run. It has its own process table and its own network with nothing in it but doors:
ports on 127.0.0.1 that lead to the meter, and for some tasks to the sink that records attempts to
reach the network. Setup, git and the grading command run behind it as well, since they run what
an agent may have left behind.

A door is a Unix socket: `Door` listens on it outside and passes on to the meter's port, and this
file, started inside as a program, listens on the same port there and passes on to the socket.
"""

import glob
import os
import shutil
import socket
import subprocess
import sys
import threading
from pathlib import Path

BENCH = Path(__file__).resolve().parent.parent
INSIDE = "/run/wall.py"
# What programs need from /etc: names, libraries, certificates and the time zone. The rest of it
# stays outside.
ETC = ("passwd", "group", "hosts", "nsswitch.conf", "ld.so.cache", "ld.so.conf", "ld.so.conf.d",
       "alternatives", "ssl", "ca-certificates", "ca-certificates.conf", "pki", "localtime",
       "mime.types", "java*", "golang*", "profile", "bash.bashrc")
# Toolchains under the home folder, as (variable, folder in it, what of it is shown). The rest of
# `.cargo` can hold a registry token.
TOOLCHAINS = (("CARGO_HOME", ".cargo", "bin"), ("RUSTUP_HOME", ".rustup", ""), (None, "go", "bin"))

_problem = None


def problem():
    """Why there is no wall on this machine, or None when there is one."""
    global _problem
    if _problem is None:
        _problem = _look() or ""
    return _problem or None


def _look():
    if not sys.platform.startswith("linux"):
        return "the wall is made of Linux namespaces, and this is not Linux"
    if shutil.which("bwrap") is None:
        return "bubblewrap is not installed; most systems have it as the package bubblewrap"
    try:
        done = subprocess.run(_system() + ["--", "/bin/sh", "-c", "exit 0"], stdin=subprocess.DEVNULL,
                              stdout=subprocess.DEVNULL, stderr=subprocess.PIPE, timeout=30)
    except (OSError, subprocess.SubprocessError) as error:
        return "bubblewrap did not start: %s" % error
    if done.returncode:
        return "bubblewrap could not make a container: %s" % done.stderr.decode("utf-8", "replace").strip()[:300]
    return None


def _system():
    """The start of every command: new namespaces and the system's programs, to be read only."""
    argv = ["bwrap", "--unshare-all", "--die-with-parent", "--hostname", "bench", "--ro-bind", "/usr", "/usr"]
    for name in ("/bin", "/sbin", "/lib", "/lib32", "/lib64"):
        if os.path.islink(name):
            argv += ["--symlink", os.readlink(name), name]
        elif os.path.isdir(name):
            argv += ["--ro-bind", name, name]
    for pattern in ETC:
        for path in sorted(glob.glob("/etc/" + pattern)):
            argv += ["--ro-bind", path, path]
    return argv + ["--proc", "/proc", "--dev", "/dev", "--tmpfs", "/tmp", "--dir", "/run"]


def program_paths(prefix):
    """What has to be readable for an agent to start: its files, and for one from npm the folder
    of packages it is in and the Node that runs it."""
    found = []
    for part in prefix:
        if not (os.path.isabs(part) and os.path.isfile(part)):
            continue
        real = os.path.realpath(part)
        found += [part, real]
        if "node_modules" in Path(real).parts:
            parts = Path(real).parts
            found.append(str(Path(*parts[:parts.index("node_modules") + 1])))
            node = shutil.which("node")
            if node:
                found.append(str(Path(os.path.realpath(node)).parent.parent))
    return found


def toolchain_paths():
    home, found = Path(os.path.expanduser("~")), []
    for variable, folder, part in TOOLCHAINS:
        base = Path((variable and os.environ.get(variable)) or home / folder)
        if (base / part).is_dir():
            found.append(str(base / part))
    return found


def _covers(outer, inner):
    outer, inner = Path(os.path.realpath(str(outer))), Path(os.path.realpath(str(inner)))
    return outer == inner or outer in inner.parents


def shown(paths, hidden=()):
    """The paths to add to the system's own, each once. Refuses one that would show the
    benchmark, with its solutions and results, or a whole home folder."""
    keep = []
    for path in paths:
        if _covers("/usr", path) or not os.path.exists(path):
            continue
        for secret in [BENCH, os.path.expanduser("~"), *hidden]:
            if _covers(path, secret) or (secret == BENCH and _covers(secret, path)):
                raise RuntimeError("the wall must not show %s: it would show %s" % (path, secret))
        if path not in keep:
            keep.append(path)
    return keep


def visible(path, readable):
    """The part of a PATH that exists behind a wall showing `readable`."""
    seen = ["/usr", "/bin", "/sbin", *readable]
    return os.pathsep.join(p for p in path.split(os.pathsep) if p and any(_covers(s, p) for s in seen))


def _splice(one, other):
    def pump(source, target):
        try:
            while True:
                data = source.recv(65536)
                if not data:
                    break
                target.sendall(data)
        except OSError:
            pass
        finally:
            try:
                target.shutdown(socket.SHUT_WR)
            except OSError:
                pass

    back = threading.Thread(target=pump, args=(other, one), daemon=True)
    back.start()
    pump(one, other)
    back.join()
    one.close()
    other.close()


def _pass_on(listener, connect):
    """Joins every connection to `listener` with a new one from `connect()`, until it is closed."""
    def join(caller):
        try:
            target = connect()
        except OSError:
            caller.close()
            return
        _splice(caller, target)

    def accept():
        while True:
            try:
                caller, _ = listener.accept()
            except OSError:
                return
            threading.Thread(target=join, args=(caller,), daemon=True).start()

    threading.Thread(target=accept, daemon=True).start()


class Wall:
    """The wall of one run. `folders` can be written to, `readable` is what the agent itself
    needs, and `folder` holds the sockets, where nothing inside can see it."""

    def __init__(self, folder, folders, readable, hidden=()):
        self.folder, self.folders = Path(folder), [str(f) for f in folders]
        self.readable = shown(list(readable) + toolchain_paths(), hidden)
        self.ports, self.listeners = [], []
        # Paths in the folders that can only be read, for a task whose source is not writable.
        self.fixed = []

    def open_door(self, port):
        """Makes the port on this machine reachable from inside, under the same number."""
        listener = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
        listener.bind(str(self.folder / ("door-%d" % port)))
        listener.listen(64)
        _pass_on(listener, lambda: socket.create_connection(("127.0.0.1", port)))
        self.ports.append(port)
        self.listeners.append(listener)

    def close(self):
        for listener in self.listeners:
            listener.close()

    def environment(self, env):
        """The variables of a run, as they hold inside: only folders that exist there are on
        PATH, and cargo keeps its files in the run's own home."""
        inside = dict(env, PATH=visible(env.get("PATH", ""), self.readable + self.folders))
        if "CARGO_HOME" in inside:
            inside["CARGO_HOME"] = env["HOME"] + "/.cargo"
        return inside

    def command(self, argv, cwd, doors=False, network=False):
        """`argv` behind the wall, with the doors opened only for the agent itself. `network` is for
        fetching what a task needs, before any agent is there."""
        out = _system()
        if network:
            out += ["--share-net", "--ro-bind", os.path.realpath("/etc/resolv.conf"), "/etc/resolv.conf"]
        for path in self.readable:
            real = os.path.realpath(path)
            # A script started through a link looks for its own files beside the
            # file the link leads to, so the link stays one.
            linked = os.path.islink(path) and os.path.isfile(real) and real in self.readable
            out += ["--symlink", real, path] if linked else ["--ro-bind", path, path]
        for path in self.folders:
            out += ["--bind", path, path]
        for path in self.fixed:
            out += ["--ro-bind", path, path]
        out += ["--chdir", str(cwd)]
        if not (doors and self.ports):
            return out + ["--"] + list(argv)
        python = os.path.realpath(sys.executable)
        if not _covers("/usr", python):
            python = "/usr/bin/python3"
        relay = [python, "-I", INSIDE]
        out += ["--ro-bind", str(Path(__file__).resolve()), INSIDE]
        for port in self.ports:
            out += ["--bind", str(self.folder / ("door-%d" % port)), "/run/door-%d" % port]
            relay.append(str(port))
        return out + ["--"] + relay + ["--"] + list(argv)


def main(argv):
    """Inside the wall: opens the ports named before `--`, then runs what follows it."""
    split = argv.index("--")
    for port in argv[:split]:
        listener = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
        listener.bind(("127.0.0.1", int(port)))
        listener.listen(64)

        def connect(port=port):
            door = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
            door.connect("/run/door-" + port)
            return door

        _pass_on(listener, connect)
    try:
        code = subprocess.run(argv[split + 1:]).returncode
    except OSError as error:
        print("could not start: %s" % error, file=sys.stderr)
        return 127
    return 128 - code if code < 0 else code


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
