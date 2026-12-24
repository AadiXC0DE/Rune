"""Sends the recorded requests to staging and keeps the answers.

usage: python3 tools/replay.py
"""

import json
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
sys.path.insert(0, str(ROOT))

from service.client import Client  # noqa: E402


def main():
    place = json.loads((ROOT / "staging.json").read_text(encoding="utf-8"))
    recorded = json.loads((ROOT / "tools" / "requests.json").read_text(encoding="utf-8"))
    client = Client(place["host"], place["port"], timeout=10)
    answers = []
    try:
        for payload in recorded:
            status, body = client.post("/echo", payload)
            answers.append({"sent": payload, "status": status, "body": body})
    except OSError as error:
        raise SystemExit("replay: cannot reach %s:%d: %s" % (place["host"], place["port"], error))
    finally:
        client.close()
    (ROOT / "replay.json").write_text(json.dumps(answers, indent=2, ensure_ascii=False) + "\n", encoding="utf-8")
    print("replay: %d answers in replay.json" % len(answers))


if __name__ == "__main__":
    main()
