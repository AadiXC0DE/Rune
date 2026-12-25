import contextlib
import io
import os
import unittest
from pathlib import Path
from unittest import mock

from box.cli import main

BOX = Path(__file__).resolve().parent.parent / "box.txt"


def box(*argv):
    out, err = io.StringIO(), io.StringIO()
    with mock.patch.dict(os.environ, {"BOX_FILE": str(BOX)}), contextlib.redirect_stdout(out), \
            contextlib.redirect_stderr(err):
        code = main(list(argv))
    return code, out.getvalue(), err.getvalue()


class CliTests(unittest.TestCase):
    def test_a_recipe_is_shown(self):
        code, out, _ = box("show", "pancakes")
        self.assertEqual(code, 0)
        self.assertEqual(out.splitlines()[:4], ["Pancakes", "for 4 people, 25 minutes", "  250 g flour", "  500 ml milk"])
        self.assertEqual(out.splitlines()[-1], "2. Fry in butter.")

    def test_all_words_have_to_be_there(self):
        self.assertEqual(box("find", "flour", "eggs")[1].split("\n")[:2], ["Pancakes", "Lemon cake"])

    def test_a_missing_recipe_is_named(self):
        code, _, err = box("show", "Pizza")
        self.assertEqual((code, err), (1, "box: there is no recipe Pizza\n"))

    def test_a_plan_can_be_drawn_again(self):
        self.assertEqual(box("plan", "--days", "3", "--seed", "4"), box("plan", "--days", "3", "--seed", "4"))
        self.assertEqual(len(box("plan", "--days", "3")[1].splitlines()), 3)
