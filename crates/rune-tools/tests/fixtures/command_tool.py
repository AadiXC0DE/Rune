"""A command tool for the tests: reads its JSON arguments on stdin and acts on them.

Standard library only, so it runs wherever a Python 3 interpreter does.
"""

import json
import os
import sys
import time


def main():
    arguments = json.load(sys.stdin)
    mode = arguments.get("mode", "text")
    if mode == "text":
        sys.stdout.write("echo " + json.dumps(arguments, sort_keys=True))
    elif mode == "json":
        json.dump({"content": "structured " + arguments.get("word", "")}, sys.stdout)
    elif mode == "error":
        json.dump({"content": "the tool refused", "is_error": True}, sys.stdout)
    elif mode == "odd_json":
        json.dump({"content": 7}, sys.stdout)
    elif mode == "fail":
        sys.stdout.write("partial output\n")
        sys.stderr.write("first line\nsomething broke\n")
        return 3
    elif mode == "sleep":
        time.sleep(30)
    elif mode == "cwd":
        sys.stdout.write(os.getcwd())
    elif mode == "flood":
        sys.stdout.write("x" * 200000)
    return 0


if __name__ == "__main__":
    sys.exit(main())
