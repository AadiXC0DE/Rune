#!/usr/bin/env python3
"""A notification hook: tells you when rune needs you or has finished.

Add it to the user configuration (hooks run from the user file only):

    [[hooks]]
    event = "notification"
    name = "notify"
    argv = ["python3", "/path/to/examples/hooks/notify.py"]

It reads the event rune sends on standard input and shows a desktop
notification: a toast on Windows, Notification Center on macOS, `notify-send`
on Linux. Two optional destinations, used instead of the desktop when given in
the hook's argv:

    --ntfy <topic>          POST to https://ntfy.sh/<topic> (a phone app shows it)
    --ntfy-server <url>     use this ntfy server instead of ntfy.sh
    --webhook <url>         POST {"text": "..."} as JSON (chat webhooks)

For example `argv = ["python3", "/path/to/notify.py", "--ntfy", "my-topic"]`.
Nothing leaves the machine unless one of them is given. The hook never fails
the session: any error is printed and the exit status stays zero.
"""

from __future__ import annotations

import json
import os
import shutil
import subprocess
import sys
import urllib.request
from typing import Callable, Dict, List, Optional, Tuple

TITLES = {
    "approval_needed": "rune needs your approval",
    "turn_finished": "rune finished",
    "turn_failed": "rune stopped with an error",
}

MAX_MESSAGE = 300


def describe(event: dict) -> Tuple[str, str]:
    """The notification's title and body for one event."""
    kind = event.get("kind", "")
    title = TITLES.get(kind, "rune")
    message = " ".join(str(event.get("message", "")).split())
    if len(message) > MAX_MESSAGE:
        message = message[: MAX_MESSAGE - 3].rstrip() + "..."
    workspace = os.path.basename(str(event.get("cwd", "")).rstrip("/\\"))
    if workspace:
        title = "%s (%s)" % (title, workspace)
    return title, message or title


def options(argv: List[str]) -> Dict[str, str]:
    """The `--name value` pairs after the program name."""
    found: Dict[str, str] = {}
    words = iter(argv)
    for word in words:
        if word in ("--ntfy", "--ntfy-server", "--webhook"):
            found[word[2:]] = next(words, "")
    return found


def plan(
    title: str,
    body: str,
    env: Dict[str, str],
    platform: str,
    which: Callable[[str], Optional[str]],
) -> Tuple[str, object]:
    """What to do: ("http", (url, data, headers)), ("run", argv) or ("none", reason)."""
    topic = env.get("ntfy", "").strip()
    if topic:
        server = env.get("ntfy-server", "https://ntfy.sh").rstrip("/")
        return "http", (
            "%s/%s" % (server, topic),
            body.encode("utf-8"),
            {"Title": title.encode("ascii", "replace").decode("ascii")},
        )
    webhook = env.get("webhook", "").strip()
    if webhook:
        data = json.dumps({"text": "%s: %s" % (title, body)}).encode("utf-8")
        return "http", (webhook, data, {"Content-Type": "application/json"})
    if platform.startswith("win"):
        shell = which("powershell") or which("pwsh")
        if not shell:
            return "none", "no PowerShell to show a toast"
        return "run", [shell, "-NoProfile", "-NonInteractive", "-Command", toast_script(title, body)]
    if platform == "darwin":
        script = "display notification %s with title %s" % (apple_string(body), apple_string(title))
        return "run", ["osascript", "-e", script]
    sender = which("notify-send")
    if not sender:
        return "none", "notify-send is not installed"
    return "run", [sender, "--app-name=rune", title, body]


def apple_string(text: str) -> str:
    """An AppleScript string literal."""
    return '"%s"' % text.replace("\\", "\\\\").replace('"', '\\"')


def powershell_string(text: str) -> str:
    """A PowerShell single-quoted literal."""
    return "'%s'" % text.replace("'", "''")


def toast_script(title: str, body: str) -> str:
    """A PowerShell script that shows a Windows toast with no extra modules."""
    return "\n".join([
        "[Windows.UI.Notifications.ToastNotificationManager, Windows.UI.Notifications, "
        "ContentType = WindowsRuntime] | Out-Null",
        "$template = [Windows.UI.Notifications.ToastNotificationManager]::"
        "GetTemplateContent([Windows.UI.Notifications.ToastTemplateType]::ToastText02)",
        "$texts = $template.GetElementsByTagName('text')",
        "$texts.Item(0).AppendChild($template.CreateTextNode(%s)) | Out-Null" % powershell_string(title),
        "$texts.Item(1).AppendChild($template.CreateTextNode(%s)) | Out-Null" % powershell_string(body),
        "$toast = [Windows.UI.Notifications.ToastNotification]::new($template)",
        # A registered app id is needed for the toast to show; PowerShell's own is.
        "$app = '{1AC14E77-02E7-4E5D-B744-2EB1AE5198B7}\\WindowsPowerShell\\v1.0\\powershell.exe'",
        "[Windows.UI.Notifications.ToastNotificationManager]::CreateToastNotifier($app).Show($toast)",
    ])


def deliver(action: str, detail: object) -> None:
    if action == "http":
        url, data, headers = detail  # type: ignore[misc]
        request = urllib.request.Request(url, data=data, headers=headers, method="POST")
        with urllib.request.urlopen(request, timeout=10) as response:
            response.read(1024)
    elif action == "run":
        subprocess.run(detail, check=False, timeout=15,  # type: ignore[arg-type]
                       stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)


def main(argv: List[str]) -> int:
    try:
        event = json.loads(sys.stdin.read() or "{}")
    except ValueError:
        print("notify: the event was not JSON", file=sys.stderr)
        return 0
    title, body = describe(event)
    action, detail = plan(title, body, options(argv[1:]), sys.platform, shutil.which)
    if action == "none":
        print("notify: %s" % detail, file=sys.stderr)
        return 0
    try:
        deliver(action, detail)
    except Exception as error:  # a notification must never fail the session
        print("notify: %s" % error, file=sys.stderr)
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv))
