"""Test adapter: keeps a conversation in its home and sends all of it with every message.

KIT_TALK changes what it does: `forget` begins anew each time, `shorten` drops the start before
the fourth message, `litter` leaves a file behind at the first one."""

import os
import sys

NAME = "talker"
BIN = sys.executable
VERSION_CMD = ["--version"]
HELP_FLAGS = []
VERIFIED = True
WALL = "never"
CONTINUES = True

CODE = """
import json, os, sys, urllib.request
url, model, key, turn, how, text = sys.argv[1:]
turn, path = int(turn), os.path.expanduser("~/talk.json")
talk = json.load(open(path)) if turn > 1 and how != "forget" else []
if how == "shorten" and turn == 4:
    talk = talk[-1:]
print(sorted(os.listdir(".")))
def ask():
    body = json.dumps({"model": model, "tools": [{"type": "function", "function": {"name": "x"}}],
                       "messages": talk}).encode()
    request = urllib.request.Request(url + "/v1/chat/completions", data=body, headers={
        "content-type": "application/json", "authorization": "Bearer " + key,
        **json.loads(os.environ.get("KIT_HEADERS", "{}"))})
    reply = json.load(urllib.request.urlopen(request, timeout=20))
    talk.append({"role": "assistant", "content": reply["choices"][0]["message"]["content"]})
talk.append({"role": "user", "content": text})
ask()
talk.append({"role": "tool", "tool_call_id": "1", "content": "seen"})
ask()
json.dump(talk, open(path, "w"))
if how == "litter" and turn == 1:
    open("notes.txt", "w").write("x")
print("ada" if turn == 1 else talk[-1]["content"])
"""


def prepare(ctx):
    argv = [sys.executable, "-c", CODE, ctx["proxy_url"], ctx["model"], ctx["key"], str(ctx["turn"]),
            os.environ.get("KIT_TALK", ""), ctx["prompt"]]
    return {"argv": argv, "env": {"KIT_HEADERS": os.environ.get("KIT_HEADERS", "{}")}, "files": {}}
