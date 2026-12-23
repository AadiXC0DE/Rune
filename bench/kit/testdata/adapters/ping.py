"""Test adapter: makes one streaming chat request to the proxy, with the extra headers KIT_HEADERS
holds as JSON, which tell the fake API to fail or to stop halfway."""

import os
import sys

NAME = "ping"
BIN = sys.executable
VERSION_CMD = ["--version"]
HELP_FLAGS = []
VERIFIED = True
WALL = "never"

CODE = """
import json, sys, urllib.request
body = json.dumps({"model": sys.argv[2], "stream": True,
                   "stream_options": {"include_usage": True},
                   "messages": [{"role": "user", "content": "hi"}]}).encode()
req = urllib.request.Request(sys.argv[1] + "/v1/chat/completions", data=body,
                             headers=dict(json.loads(sys.argv[3]), **{"content-type": "application/json",
                                          "authorization": "Bearer " + sys.argv[4]}))
try:
    print(len(urllib.request.urlopen(req, timeout=20).read()))
except Exception as err:
    print(err)
"""


def prepare(ctx):
    argv = [sys.executable, "-c", CODE, ctx["proxy_url"], ctx["model"],
            os.environ.get("KIT_HEADERS", "{}"), ctx["key"]]
    return {"argv": argv, "env": {}, "files": {}}
