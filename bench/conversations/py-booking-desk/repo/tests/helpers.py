import contextlib
import io
import os
import tempfile
import unittest
from pathlib import Path
from unittest import mock

from desk.cli import main


class DeskCase(unittest.TestCase):
    """Runs the command line against a file of its own."""

    def setUp(self):
        folder = tempfile.TemporaryDirectory()
        self.addCleanup(folder.cleanup)
        self.folder = Path(folder.name)
        self.file = self.folder / "desk.json"
        patch = mock.patch.dict(os.environ, {"DESK_FILE": str(self.file)})
        patch.start()
        self.addCleanup(patch.stop)

    def desk(self, *argv):
        out, err = io.StringIO(), io.StringIO()
        with contextlib.redirect_stdout(out), contextlib.redirect_stderr(err):
            try:
                code = main(list(argv))
            except SystemExit as stop:
                code = stop.code
        return code, out.getvalue(), err.getvalue()
