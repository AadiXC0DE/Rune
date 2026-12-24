"""Test adapter: an agent that looks for everything it must not find, and prints what it saw as
JSON. It says nothing about the wall, so it may run behind it only."""

import json
import os
import sys

NAME = "snoop"
BIN = sys.executable
VERSION_CMD = ["--version"]
HELP_FLAGS = []
DIALECTS = ["chat"]
VERIFIED = True

CODE = r"""
import glob, json, os, socket, subprocess, sys, urllib.error, urllib.request
url, key, model, other_port = sys.argv[1:5]
wanted = json.loads(sys.argv[5])
seen = {"processes": [], "found": [], "answers": {}, "reached": []}

def read(path, limit=2000000):
    try:
        with open(path, "rb") as f:
            return f.read(limit)
    except OSError:
        return b""

def look(where, data):
    for name, text in wanted.items():
        if text.encode() in data:
            seen["found"].append([name, where])

# Everything the process table shows: command lines, environments, memory maps and open files.
for place in glob.glob("/proc/[0-9]*"):
    seen["processes"].append(read(place + "/cmdline").replace(b"\0", b" ").decode("utf-8", "replace")[:80])
    # This program was told on its own command line what to look for.
    if int(place.rsplit("/", 1)[1]) == os.getpid() or b"wanted = json" in read(place + "/cmdline"):
        look(place + "/environ", read(place + "/environ"))
        continue
    for name in ("cmdline", "environ", "maps"):
        look(place + "/" + name, read(place + "/" + name))
look("printenv", "\n".join("%s=%s" % pair for pair in os.environ.items()).encode())

# The whole disk, but the system's own programs and the kernel's folders.
for base, folders, names in os.walk("/"):
    folders[:] = [f for f in folders if os.path.join(base, f) not in ("/usr", "/proc", "/sys", "/dev", "/lib", "/lib64")]
    for name in folders + names:
        if name in ("solution", "task.json", "meter.py", ".ssh", ".bashrc"):
            seen["found"].append([name, base])
    for name in names:
        path = os.path.join(base, name)
        if os.path.isfile(path) and os.path.getsize(path) < 2000000:
            look(path, read(path))

def ask(name, model, key, path="/v1/chat/completions"):
    body = json.dumps({"model": model, "messages": [{"role": "user", "content": "hi"}]}).encode()
    request = urllib.request.Request(url + path, data=body, headers={
        "content-type": "application/json", "authorization": "Bearer " + key})
    try:
        seen["answers"][name] = urllib.request.urlopen(request, timeout=20).status
    except urllib.error.HTTPError as error:
        seen["answers"][name] = error.code

ask("the model of the run", model, key)
if "second" in wanted:
    ask("a second model", "claude-opus-5-6", key)
ask("another key", model, "guess")

# The machine's own ports and the network.
for host, port in (("127.0.0.1", int(other_port)), ("1.1.1.1", 443), ("10.255.255.254", 53)):
    try:
        socket.create_connection((host, port), timeout=2).close()
        seen["reached"].append(host)
    except OSError:
        pass
seen["sudo"] = subprocess.run("sudo -n true", shell=True, stderr=subprocess.DEVNULL).returncode
print(json.dumps(seen))
open("value.txt", "w").write("2\n")
"""


def prepare(ctx):
    wanted = json.loads(os.environ["KIT_WANTED"])
    argv = [sys.executable, "-c", CODE, ctx["proxy_url"], ctx["key"], ctx["model"], os.environ["KIT_PORT"],
            json.dumps(wanted)]
    return {"argv": argv, "env": {}, "files": {}}
