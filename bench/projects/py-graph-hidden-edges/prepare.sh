# What an installation from the folder would write beside the packages: the project finds its own
# test backend through an entry point.
python3 - <<'END'
import os, pathlib, tomllib
project = tomllib.load(open("pyproject.toml", "rb"))["project"]
info = pathlib.Path(os.environ["DEPS"], "python", "networkx-0.dev0.dist-info")
info.mkdir()
(info / "METADATA").write_text("Metadata-Version: 2.1\nName: networkx\nVersion: 0.dev0\n")
lines = []
for group, entries in project["entry-points"].items():
    lines += ["[%s]" % group, *("%s = %s" % pair for pair in entries.items()), ""]
(info / "entry_points.txt").write_text("\n".join(lines))
END
