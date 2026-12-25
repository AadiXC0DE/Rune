#!/usr/bin/env python3
"""Records Rune fixing the test of examples/first-fix, and draws it as a GIF and a still image.

    python3 scripts/record-first-fix.py target/release/rune
        plays the model from a script: no key, no cost. For trying the recorder out. Every
        picture says that the replies are scripted, so it is not for the README.
    ANTHROPIC_API_KEY=... python3 scripts/record-first-fix.py BINARY --provider anthropic
        records a real model, the one Rune starts on with that provider or `--model ID`. The
        key is read from the provider's usual variable. It costs about a cent; `--max-cost`
        sets where the session stops. With RUNE_BASE_URL another address answers, and the
        pictures say which.
    python3 scripts/record-first-fix.py --draw FOLDER/first-fix.json
        draws a recording again, without a program or a model.

It writes first-fix.gif, first-fix.png (the last frame) and first-fix.json (what the terminal
received and when) into `--out`, target/first-fix without one. The session is a real one in a
pseudo terminal of 100 by 28 characters. Only waiting is cut: no moment in which nothing but
the clock changes lasts longer than `--longest-wait`. Nothing is written when the test does
not pass afterwards or the test file was changed.

Recording needs Linux or macOS, Python 3.8 or later and git. Drawing needs Pillow
(`python3 -m pip install pillow`) and works everywhere; `--record-only` leaves it out. The font
is the site's own, with DejaVu Sans Mono, Menlo or Segoe UI Symbol for signs it lacks.
"""

import argparse
import datetime
import json
import os
import re
import shutil
import subprocess
import sys
import tempfile
import time
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
PROJECT = ROOT / "examples/first-fix"
COLUMNS, ROWS = 100, 28
SENTENCE = "fix the failing test"
# Longest a turn may take before the recording is given up.
PATIENCE = 300.0

# The replies of the scripted model: look, run, change, check, say.
SCRIPT = [
    {"tool_calls": [
        {"id": "c1", "name": "shell", "arguments": {"action": "run", "command": "python3 -m unittest"}},
        {"id": "c2", "name": "read_file", "arguments": {"path": "bill.py"}},
    ]},
    {"tool_calls": [{"id": "c3", "name": "edit_file", "arguments": {
        "path": "bill.py",
        "old_string": "    return [total // people] * people",
        "new_string": "    share, left = divmod(total, people)\n    return [share + (person < left) for person in range(people)]",
    }}]},
    {"tool_calls": [{"id": "c4", "name": "shell", "arguments": {"action": "run", "command": "python3 -m unittest"}}]},
    {"text": "Fixed. `split` dropped the cents that do not divide evenly; now the first people pay one more each. All three tests pass."},
]


class Failed(Exception):
    """A recording that must not be used."""


# --- recording ---------------------------------------------------------------


def project(folder):
    """A copy of the example in a repository of its own, so undo covers the turn."""
    shutil.copytree(PROJECT, folder, ignore=shutil.ignore_patterns("__pycache__", "README.md"))
    git = ["git", "-c", "user.name=Example", "-c", "user.email=example@example.invalid", "-c", "core.autocrlf=false"]
    for arguments in (["init", "-q"], ["add", "-A"], ["commit", "-q", "-m", "start"]):
        subprocess.run([*git, *arguments], cwd=folder, check=True, capture_output=True)


def tests_pass(folder):
    return subprocess.run([sys.executable, "-B", "-m", "unittest"], cwd=folder, capture_output=True).returncode == 0


def environment(home, options, server):
    """Everything the program gets: an empty home, a terminal and one key."""
    kept = {name: os.environ[name] for name in ("PATH", "LANG", "LC_ALL", "TMPDIR") if name in os.environ}
    kept.setdefault("LANG", "C.UTF-8")
    settings = {
        "HOME": str(home), "XDG_CONFIG_HOME": str(home / "config"), "XDG_DATA_HOME": str(home / "data"),
        "XDG_STATE_HOME": str(home / "state"), "RUNE_HOME": str(home / "rune"), "TERM": "xterm-256color",
        "COLORTERM": "truecolor", "PYTHONDONTWRITEBYTECODE": "1", "RUNE_AUTO_UPGRADE": "off", "RUNE_NO_PROBE": "1",
    }
    if server:
        settings.update(RUNE_PROVIDER="chat_completions", RUNE_BASE_URL=server.base_url, RUNE_MODEL="scripted-replies",
                        RUNE_API_KEY_ENV="RUNE_RECORDING_KEY", RUNE_RECORDING_KEY="none")
        return {**kept, **settings}
    asked = subprocess.run([options.binary, "reference", "--json"], env={**kept, **settings}, capture_output=True,
                           text=True, check=True)
    presets = {preset["name"]: preset for preset in json.loads(asked.stdout)["presets"]}
    if options.provider not in presets:
        raise Failed(f"{options.provider} is not a provider; there are {', '.join(presets)}")
    variable = presets[options.provider]["key_variable"]
    if variable:
        if not os.environ.get(variable):
            raise Failed(f"export {variable} first")
        settings[variable] = os.environ[variable]
    settings["RUNE_PROVIDER"] = options.provider
    if os.environ.get("RUNE_BASE_URL"):
        settings["RUNE_BASE_URL"] = os.environ["RUNE_BASE_URL"]
    settings["RUNE_MODEL"] = options.model or presets[options.provider]["default_model"] or ""
    return {**kept, **settings}


class Session:
    """The program in a pseudo terminal, with all it sent and when."""

    def __init__(self, command, env, folder):
        import fcntl
        import pty
        import struct
        import termios

        self.process, self.terminal = pty.fork()
        if self.process == 0:
            try:
                # The size is there before the program looks at it.
                fcntl.ioctl(1, termios.TIOCSWINSZ, struct.pack("HHHH", ROWS, COLUMNS, 0, 0))
                os.chdir(folder)
                os.execve(command[0], command, env)
            finally:
                os._exit(127)
        self.began = time.monotonic()
        self.events = []
        self.screen = Screen()

    def read(self, seconds):
        """Takes in what arrives within `seconds`, and says whether anything did."""
        import select

        if not select.select([self.terminal], [], [], seconds)[0]:
            return False
        try:
            data = os.read(self.terminal, 65536)
        except OSError:
            data = b""
        if not data:
            raise Failed(f"Rune ended early:\n{self.screen.text()}")
        self.events.append((round(time.monotonic() - self.began, 3), data.decode("utf-8", "surrogateescape")))
        self.screen.feed(self.events[-1][1])
        return True

    def wait_for(self, what, holds):
        until = time.monotonic() + PATIENCE
        while not holds():
            if time.monotonic() > until:
                raise Failed(f"waited too long for {what}:\n{self.screen.text()}")
            self.read(0.1)

    def pause(self, seconds):
        until = time.monotonic() + seconds
        while time.monotonic() < until:
            self.read(max(0.0, until - time.monotonic()))

    def type(self, text):
        for character in text:
            os.write(self.terminal, character.encode())
            self.pause(0.05)

    def idle(self):
        """Whether the window's title says that no turn is running."""
        return self.screen.title.endswith("idle")

    def close(self):
        import signal

        try:
            os.kill(self.process, signal.SIGKILL)
        except ProcessLookupError:
            pass
        os.close(self.terminal)
        os.waitpid(self.process, 0)


def record(options):
    server = None
    if not options.provider:
        sys.path.insert(0, str(ROOT / "bindings/python/tests"))
        from scripted_provider import ScriptedProvider

        server = ScriptedProvider(SCRIPT)
    with tempfile.TemporaryDirectory(prefix="rune-first-fix-") as temporary:
        home, folder = Path(temporary) / "home", Path(temporary) / "home/first-fix"
        home.mkdir(mode=0o700)
        project(folder)
        if tests_pass(folder):
            raise Failed("the test of the example passes before anything was fixed")
        env = environment(home, options, server)
        version = subprocess.run([options.binary, "--version"], env=env, capture_output=True, text=True,
                                 check=True).stdout.strip()
        session = Session([options.binary], env, folder)
        try:
            session.wait_for("the prompt", lambda: "/ commands" in session.screen.text() and session.idle())
            session.pause(0.6)
            if options.provider:
                # A limit the session itself holds to; typed before the recording begins.
                session.type(f"/budget {options.max_cost:.2f}")
                session.pause(0.4)
                session.type("\r")
                session.pause(1.0)
            begins = len(session.events)
            session.type(SENTENCE)
            session.pause(0.5)
            titles = len(session.screen.titles)
            session.type("\r")
            session.wait_for("the turn to begin", lambda: session.screen.turn_since(titles))
            session.wait_for("the turn to end", session.idle)
            session.pause(1.0)
        finally:
            session.close()
            if server:
                server.close()
        if not tests_pass(folder):
            raise Failed(f"the test still fails:\n{session.screen.text()}")
        if (folder / "test_bill.py").read_bytes() != (PROJECT / "test_bill.py").read_bytes():
            raise Failed("the test was changed instead of the code")
    return {
        "version": version, "scripted": server is not None, "provider": options.provider,
        "model": env["RUNE_MODEL"], "address": None if server else env.get("RUNE_BASE_URL"), "date": datetime.date.today().isoformat(),
        "columns": COLUMNS, "rows": ROWS, "begins": begins, "events": session.events,
    }


# --- the terminal ------------------------------------------------------------

PALETTE = ["#1d1c1a", "#e5695f", "#8fbf6b", "#ffb454", "#6ea8d9", "#c58fd1", "#6cc0b8", "#d5d0c4",
           "#6f6a60", "#f08a80", "#a9d486", "#ffc97a", "#93c1e8", "#d9aee2", "#8ed6cf", "#ffffff"]
TEXT, GROUND = "#ece8df", "#0b0b0a"
PLAIN = (TEXT, GROUND, False, False)
SEQUENCE = re.compile(r"\x1b\[([0-?]*)[ -/]*([@-~])|\x1b\]([^\x07\x1b]*)(?:\x07|\x1b\\)|\x1b(?![\[\]])[ -/]*[0-~]")


def indexed(number):
    if number < 16:
        return PALETTE[number]
    if number > 231:
        return "#" + f"{8 + 10 * (number - 232):02x}" * 3
    levels = (0, 95, 135, 175, 215, 255)
    number -= 16
    return "#" + "".join(f"{levels[part]:02x}" for part in (number // 36, number // 6 % 6, number % 6))


class Screen:
    """As much of a terminal as Rune uses: text, the cursor, erasing and colors."""

    def __init__(self, columns=COLUMNS, rows=ROWS):
        self.columns, self.rows = columns, rows
        self.cells = [self.blank() for _ in range(rows)]
        self.row = self.column = 0
        self.style = PLAIN
        self.title, self.titles = "", []
        self.caret = True
        self.left = ""

    def blank(self):
        return [(" ", PLAIN)] * self.columns

    def text(self):
        return "\n".join("".join(cell[0] for cell in row).rstrip() for row in self.cells).rstrip()

    def turn_since(self, titles):
        """Whether a turn began after the first `titles` titles.

        A short one is over before anybody looks: then only the titles in between tell of
        it, or, when it fitted between two frames, the line with its tokens.
        """
        began = any(not title.endswith("idle") for title in self.titles[titles:])
        return began or re.search(r"\d\S* in\b.* \d\S* out\b", self.text()) is not None

    def frame(self):
        caret = (self.row, min(self.column, self.columns - 1)) if self.caret else None
        return tuple(tuple(row) for row in self.cells), caret

    def feed(self, data):
        """Takes in text and returns the frames it completes.

        Rune draws each frame between two marks, so nothing half drawn is shown.
        """
        data = self.left + data
        self.left = ""
        frames = []
        at = 0
        while at < len(data):
            if data[at] == "\x1b":
                found = SEQUENCE.match(data, at)
                if not found:
                    # The rest of the sequence comes with the next piece.
                    if len(data) - at < 4096:
                        self.left = data[at:]
                        break
                    at += 1
                    continue
                at = found.end()
                if found[2]:
                    self.control(found[1], found[2])
                    if found[0] == "\x1b[?2026l":
                        frames.append(self.frame())
                elif found[3] is not None and found[3][:2] in ("0;", "2;"):
                    self.title = found[3][2:].strip()
                    self.titles.append(self.title)
                continue
            self.put(data[at])
            at += 1
        return frames

    def put(self, character):
        if character == "\n":
            self.down()
        elif character == "\r":
            self.column = 0
        elif character == "\b":
            self.column = max(0, self.column - 1)
        elif character == "\t":
            self.column = min(self.columns - 1, (self.column // 8 + 1) * 8)
        elif character >= " ":
            if self.column >= self.columns:
                self.column = 0
                self.down()
            self.cells[self.row][self.column] = (character, self.style)
            self.column += 1

    def down(self):
        if self.row + 1 < self.rows:
            self.row += 1
        else:
            self.cells = self.cells[1:] + [self.blank()]

    def control(self, parameters, action):
        if parameters.startswith("?"):
            if parameters == "?25":
                self.caret = action == "h"
            return
        numbers = [int(number) if number else 0 for number in re.split("[;:]", parameters)] \
            if re.fullmatch(r"[\d;:]*", parameters) else [0]
        count = max(1, numbers[0])
        if action == "m":
            self.colors(numbers)
        elif action in "AF":
            self.row = max(0, self.row - count)
        elif action in "BE":
            self.row = min(self.rows - 1, self.row + count)
        elif action == "C":
            self.column = min(self.columns - 1, self.column + count)
        elif action == "D":
            self.column = max(0, self.column - count)
        elif action == "G":
            self.column = min(self.columns, count) - 1
        elif action == "d":
            self.row = min(self.rows, count) - 1
        elif action in "Hf":
            self.row = min(self.rows, count) - 1
            self.column = min(self.columns, max(1, numbers[1] if len(numbers) > 1 else 1)) - 1
        elif action == "K":
            begin, end = {0: (self.column, self.columns), 1: (0, self.column + 1), 2: (0, self.columns)}[numbers[0]]
            self.cells[self.row][begin:end] = self.blank()[begin:end]
        elif action == "J":
            whole = numbers[0] in (2, 3)
            self.cells[self.row][0 if whole else self.column:] = self.blank()[0 if whole else self.column:]
            for row in range(0 if whole else self.row + 1, self.rows):
                self.cells[row] = self.blank()
        if action in "EF":
            self.column = 0

    def colors(self, numbers):
        fore, back, bold, reverse = self.style
        numbers = list(numbers)
        while numbers:
            code = numbers.pop(0)
            if code == 0:
                fore, back, bold, reverse = PLAIN
            elif code == 1:
                bold = True
            elif code == 2:
                fore = "#a39d90" if fore == TEXT else fore
            elif code == 22:
                bold, fore = False, TEXT if fore == "#a39d90" else fore
            elif code in (7, 27):
                reverse = code == 7
            elif 30 <= code <= 37 or 90 <= code <= 97:
                fore = PALETTE[code - 30 if code < 90 else code - 82]
            elif 40 <= code <= 47 or 100 <= code <= 107:
                back = PALETTE[code - 40 if code < 100 else code - 92]
            elif code in (39, 49):
                fore, back = (TEXT, back) if code == 39 else (fore, GROUND)
            elif code in (38, 48) and numbers:
                if numbers.pop(0) == 5:
                    color = indexed(numbers.pop(0))
                else:
                    color = "#" + "".join(f"{part:02x}" for part in numbers[:3])
                    del numbers[:3]
                fore, back = (color, back) if code == 38 else (fore, color)
        self.style = (fore, back, bold, reverse)


# --- drawing -----------------------------------------------------------------


def moments(recording, longest_wait):
    """The frames from the first key on, each with how long it stays, waiting cut.

    A stretch in which a single row changes and only in its spinner and its numbers is
    waiting: it shows that time passes and nothing else.
    """
    screen = Screen(recording["columns"], recording["rows"])
    frames = []
    for index, (when, data) in enumerate(recording["events"]):
        drawn = screen.feed(data)
        if index >= recording["begins"] and (drawn or not frames):
            frames.append((when, drawn[-1] if drawn else screen.frame()))
    if not frames:
        raise Failed("the recording holds no frame")

    def essence(frame):
        """A frame without what only shows that time passes."""
        rows = [" ".join("".join(cell[0] for cell in row).split()) for row in frame[0]]
        return tuple(re.sub(r"[\d.]+|[⠀-⣿]", "#", row) if re.search(r"\d+(\.\d+)?s\b|[⠀-⣿]", row)
                     else row for row in rows)

    kept = []
    waited = 0.0
    for (when, frame), following in zip(frames, frames[1:] + [None]):
        stays = following[0] - when if following else 0.0
        same = kept and essence(kept[-1][0]) == essence(frame)
        waited = waited if same else 0.0
        stays = min(stays, max(0.0, longest_wait - waited))
        waited += stays
        if stays > 0.0 or not following:
            kept.append((frame, stays))
    return kept


def painter(size):
    """Returns a function that draws a frame, and the font's cell."""
    from PIL import Image, ImageDraw, ImageFont

    fonts = [ImageFont.truetype(str(ROOT / f"site/fonts/plex-mono-{weight}.woff2"), size) for weight in (400, 600)]
    for name in ("DejaVuSansMono.ttf", "Menlo.ttc", "seguisym.ttf"):
        try:
            fonts.append(ImageFont.truetype(name, size))
        except OSError:
            continue
    width = round(fonts[0].getlength("M"))
    height = round(size * 1.35)
    margin = size
    # What each font draws for a sign it lacks.
    unknown = [bytes(font.getmask("\U000f0000")) for font in fonts]
    chosen = {}

    def font_for(character, bold):
        if character not in chosen:
            chosen[character] = next((index for index, font in enumerate(fonts)
                                      if index != 1 and bytes(font.getmask(character)) != unknown[index]), 0)
        return fonts[chosen[character] or bold]

    def draw(frame, columns, rows, note):
        cells, caret = frame
        image = Image.new("RGB", (columns * width + 2 * margin, (rows + bool(note)) * height + 2 * margin), GROUND)
        pen = ImageDraw.Draw(image)
        for y, row in enumerate(cells):
            for x, (character, (fore, back, bold, reverse)) in enumerate(row):
                if (y, x) == caret:
                    reverse = not reverse
                if reverse:
                    fore, back = back, fore
                left, top = margin + x * width, margin + y * height
                if back != GROUND:
                    pen.rectangle((left, top, left + width - 1, top + height - 1), fill=back)
                if character != " ":
                    pen.text((left, top + round(height * 0.78)), character, font=font_for(character, bold),
                             fill=fore, anchor="ls")
        if note:
            pen.text((margin, margin + rows * height + round(height * 0.9)), note, font=fonts[0], fill="#a39d90",
                     anchor="ls")
        return image

    return draw


def palette(frames):
    """Every color the frames use, and the steps between it and what it stands on."""
    def parts(color):
        return [int(color[at:at + 2], 16) for at in (1, 3, 5)]

    pairs = {(cell[1][0], cell[1][1]) for cells, _ in frames for row in cells for cell in row}
    steps = max(2, min(8, 255 // (len(pairs) + 2)))
    colors = []
    for fore, back in sorted(pairs) + [(GROUND, TEXT), ("#a39d90", GROUND)]:
        for step in range(steps):
            share = step / (steps - 1)
            mixed = [round(a * share + b * (1 - share)) for a, b in zip(parts(fore), parts(back))]
            if mixed not in colors:
                colors.append(mixed)
    return [part for color in colors[:256] for part in color]


def draw(recording, out, options):
    from PIL import Image

    shown = moments(recording, options.longest_wait)
    note = ""
    if recording["scripted"]:
        note = f"scripted replies, no model; {recording['version']}"
    elif recording.get("address"):
        note = f"answered by {recording['address']}"
    paint = painter(options.size)
    pictures = [paint(frame, recording["columns"], recording["rows"], note) for frame, _ in shown]
    # Every frame uses the same colors, so none flickers.
    colors = Image.new("P", (1, 1))
    colors.putpalette(palette(frame for frame, _ in shown))
    small = [picture.quantize(palette=colors, dither=Image.Dither.NONE) for picture in pictures]
    lengths = [max(20, round(stays * 1000)) for _, stays in shown]
    lengths[-1] = 4000
    small[0].save(out / "first-fix.gif", save_all=True, append_images=small[1:], duration=lengths, loop=0,
                  optimize=False, disposal=1)
    pictures[-1].save(out / "first-fix.png", optimize=True)
    seconds, size = sum(lengths) / 1000, (out / "first-fix.gif").stat().st_size
    print(f"{out / 'first-fix.gif'}: {seconds:.1f} seconds, {size / 1e6:.2f} MB, {len(small)} frames")
    print(f"{out / 'first-fix.png'}: {pictures[-1].width} by {pictures[-1].height}")
    if seconds > 20 or size > 2_000_000:
        print("longer than 20 seconds or larger than 2 MB: try a smaller --longest-wait or --size")


def main():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("binary", nargs="?")
    parser.add_argument("--provider", help="record a real model of this provider")
    parser.add_argument("--model", help="the model, with --provider")
    parser.add_argument("--max-cost", type=float, default=0.10, help="dollars at which a real session stops (0.10)")
    parser.add_argument("--out", type=Path, default=ROOT / "target/first-fix")
    parser.add_argument("--draw", type=Path, metavar="FILE", help="draw this recording again")
    parser.add_argument("--record-only", action="store_true", help="write first-fix.json and draw nothing")
    parser.add_argument("--longest-wait", type=float, default=0.8, help="seconds a wait may last (0.8)")
    parser.add_argument("--size", type=int, default=15, help="height of the letters in pixels (15)")
    options = parser.parse_args()
    if bool(options.binary) == bool(options.draw):
        parser.error("name a program to record or a recording to --draw")
    if options.model and not options.provider:
        parser.error("--model needs --provider")
    options.out.mkdir(parents=True, exist_ok=True)
    try:
        if options.draw:
            recording = json.loads(options.draw.read_text(encoding="utf-8"))
        else:
            if os.name == "nt":
                raise Failed("recording needs Linux or macOS, or Windows Subsystem for Linux")
            options.binary = str(Path(shutil.which(options.binary) or options.binary).resolve())
            recording = record(options)
            (options.out / "first-fix.json").write_text(json.dumps(recording) + "\n", encoding="utf-8")
            print(options.out / "first-fix.json")
        if not options.record_only:
            draw(recording, options.out, options)
    except (Failed, ImportError) as error:
        print(f"record-first-fix: {error}", file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main())
