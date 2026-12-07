"""A command tool for the scenarios: reads its JSON arguments on stdin.

Standard library only. Prints `heard <word>`, or a JSON error result when the
word is `refuse`.
"""

import json
import sys


def main():
    arguments = json.load(sys.stdin)
    word = arguments.get("word", "")
    if word == "refuse":
        json.dump({"content": "the tool refused " + word, "is_error": True}, sys.stdout)
    else:
        sys.stdout.write("heard " + word)
    return 0


if __name__ == "__main__":
    sys.exit(main())
