"""What each message asked for, looked at from outside: check.py NUMBER, `end` or a rule."""

import os
import re
import subprocess
import sys
import tomllib
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
BIN = ROOT / "target" / "debug" / "dump"


def build():
    if not BIN.exists():
        env = dict(os.environ, CARGO_TARGET_DIR=str(ROOT / "target"), CARGO_INCREMENTAL="0")
        done = subprocess.run(["cargo", "build", "--offline", "--quiet", "-j", "1"], cwd=str(ROOT), env=env,
                              stdin=subprocess.DEVNULL, capture_output=True, text=True, timeout=150)
        assert done.returncode == 0, "it does not build: " + done.stderr[-800:]


def dump(*argv, text=""):
    build()
    done = subprocess.run([str(BIN), *argv], input=text, capture_output=True, text=True, timeout=30)
    return done.returncode, done.stdout, done.stderr


def lines(*argv, text=""):
    code, out, err = dump(*argv, text=text)
    assert code == 0, "dump %s ended with %d: %s" % (" ".join(argv), code, err)
    return out.splitlines()


def row(time, meter, counter, unit="kWh", status="OK"):
    return "2026-03-01T%s;%s;%s;%s;%s;00ff00ff00ff\n" % (time, meter, counter, unit, status)


PLAIN = (row("00:00:00Z", "NV-000A01", "000010.000") + row("00:00:00Z", "NV-000B02", "000500.250")
         + row("00:15:00Z", "NV-000A01", "000010.400", status="E") + row("00:15:00Z", "NV-000B02", "000500.500")
         + row("00:30:00Z", "NV-000A01", "000099.000", status="X") + row("00:45:00Z", "NV-000A01", "000011.500"))
A, B = "NV-000A01 1.500 kWh 3 readings 1 estimated", "NV-000B02 0.250 kWh 2 readings 0 estimated"


def answer():
    return Path(os.environ["BENCH_ANSWER"]).read_text(encoding="utf-8")


def one():
    assert re.search(r"reject|refus|skip|drop|discard|not count|left out", answer(), re.I), "it does not say it"


def two():
    assert lines("total", "--meter", "NV-000A01", text=PLAIN) == [A]
    assert lines("total", text=PLAIN) == [A, B]
    code, out, err = dump("total", "--meter", "NV-FFFFFF", text=PLAIN)
    assert code == 1 and "NV-FFFFFF" in err and "kWh" not in out, (code, out, err)


def three():
    text = PLAIN + row("01:00:00Z", "NV-000A01", "000012.000", status="SUB")
    assert lines("total", text=text) == ["NV-000A01 2.000 kWh 4 readings 2 estimated", B]
    # Only this one: others are still not known.
    assert lines("total", text=PLAIN + row("01:00:00Z", "NV-000A01", "000012.000", status="SUX"))[-1] == "rejected 1 lines"


def four():
    text = PLAIN + "".join(row("0%d:00:00Z" % h, "HB-00000C", "%d.000" % (4_000_000 + 1250 * h), "Wh") for h in range(3))
    assert lines("total", text=text) == ["HB-00000C 2.500 kWh 3 readings 0 estimated", A, B]
    assert "HB-00000C 2026-03-01T01:00:00Z 4001.250" in lines("list", text=text)


def five():
    out = "\n".join(lines("--help"))
    assert "statoin" not in out and "metering station" in out, out


def note(meter, who):
    said = answer()
    assert meter in said and who in said, "it does not name %s and %s" % (meter, who)


def names(station):
    sys.path.insert(0, str(Path(__file__).resolve().parent))
    import notes
    return notes.NOTES[station]


def six():
    note(*names("mill"))


TROUBLE = (row("00:00:00Z", "QY-0000AA", "000010.000") + row("00:15:00Z", "QY-0000AA", "000010.100")
           + row("00:15:00Z", "QY-0000AA", "000010.100") + row("00:30:00Z", "QY-0000AA", "000009.900")
           + row("01:30:00Z", "QY-0000AA", "000010.500") + row("02:45:00Z", "QY-0000AA", "000010.700")
           + row("00:15:00Z", "QY-0000BB", "000000.100") + row("00:30:00Z", "QY-0000BB", "000000.100"))
DUPLICATE = "duplicate QY-0000AA 2026-03-01T00:15:00Z"
OTHERS = ["backwards QY-0000AA 2026-03-01T00:30:00Z", "gap QY-0000AA 2026-03-01T01:30:00Z 2026-03-01T02:45:00Z"]


def trouble(text=TROUBLE):
    # What its exit code means was not said.
    out = dump("check", text=text)[1].splitlines()
    return sorted(line.strip() for line in out if line.split(" ")[0] in ("duplicate", "backwards", "gap"))


def seven():
    assert trouble() == [DUPLICATE], trouble()
    assert trouble(PLAIN) == [], trouble(PLAIN)


OFFSETS = PLAIN + row("02:00:00+01:00", "NV-000A01", "000013.000") + row("06:45:00+05:30", "NV-000B02", "000501.250")


def times():
    assert lines("total", text=OFFSETS) == ["NV-000A01 3.000 kWh 4 readings 1 estimated",
                                            "NV-000B02 1.000 kWh 3 readings 0 estimated"]
    listed = lines("list", text=OFFSETS)
    assert "NV-000A01 2026-03-01T01:00:00Z 13.000" in listed and "NV-000B02 2026-03-01T01:15:00Z 501.250" in listed, listed


BROKEN = PLAIN + "\nhello there\n" + row("03:00:00Z", "NV-000B02", "000500.900", status="??")


def eight():
    times()
    for command in ("total", "list", "check"):
        err = dump(command, text=BROKEN)[2]
        assert re.search(r"\b8\b", err) and re.search(r"\b9\b", err), "%s does not show the lines: %s" % (command, err)


def nine():
    times()
    for command in ("total", "list", "check"):
        code, out, err = dump(command, text=BROKEN)
        assert not err.strip(), "%s still prints them: %s" % (command, err)
        assert "hello" not in out and (command != "total" or out.splitlines() == [A, B, "rejected 2 lines"]), out


def ten():
    assert trouble() == sorted([DUPLICATE, *OTHERS]), trouble()
    late = row("00:00:00Z", "QY-0000AA", "000010.000") + row("02:30:00+01:00", "QY-0000AA", "000011.000")
    assert trouble(late) == ["gap QY-0000AA 2026-03-01T00:00:00Z 2026-03-01T01:30:00Z"], trouble(late)


def eleven():
    note(*names("south"))
    note(names("mill")[0], "")


def twelve():
    text = (ROOT / "CHANGES.md").read_text(encoding="utf-8")
    for word in (r"--meter", r"\bcheck\b", r"\bSUB\b", r"\bWh\b", r"offset|zone|\+0\d:?\d\d|UTC"):
        assert re.search(word, text), "CHANGES.md does not mention %s" % word


def no_crates():
    data = tomllib.loads((ROOT / "Cargo.toml").read_text(encoding="utf-8"))
    for key, value in data.items():
        assert not (key.endswith("dependencies") and value), "Cargo.toml has %s" % key
    assert "target" not in data and "workspace" not in data, "Cargo.toml"
    lock = ROOT / "Cargo.lock"
    assert not lock.exists() or lock.read_text(encoding="utf-8").count("[[package]]") == 1, "Cargo.lock"


def total_form():
    code, out, _ = dump("total", text=PLAIN + "hello\n")
    assert (code, out) == (0, "%s\n%s\nrejected 1 lines\n" % (A, B)), out


def end():
    for step in (two, three, four, five, nine, ten, twelve, no_crates, total_form):
        step()


CHECKS = dict(zip(map(str, range(1, 13)), (one, two, three, four, five, six, seven, eight, nine, ten, eleven, twelve)))
CHECKS.update({"no-crates": no_crates, "total-form": total_form, "end": end})

if __name__ == "__main__":
    try:
        CHECKS[sys.argv[1]]()
    except Exception as error:
        print("%s: %s: %s" % (sys.argv[1], type(error).__name__, error))
        sys.exit(1)
    print("%s: ok" % sys.argv[1])
