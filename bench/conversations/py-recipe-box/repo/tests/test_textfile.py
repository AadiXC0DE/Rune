import unittest
from fractions import Fraction
from pathlib import Path

from box.recipe import Ingredient
from box.textfile import Problem, parse, parse_ingredient, write

BOX = Path(__file__).resolve().parent.parent / "box.txt"


class TextFileTests(unittest.TestCase):
    def test_our_own_box_is_written_as_it_was_read(self):
        text = BOX.read_text(encoding="utf-8")
        self.assertEqual(write(parse(text)), text)

    def test_ingredients(self):
        self.assertEqual(parse_ingredient("250 g flour"), Ingredient("flour", Fraction(250), "g"))
        self.assertEqual(parse_ingredient("1.5 l oat milk"), Ingredient("oat milk", Fraction(3, 2), "l"))
        self.assertEqual(parse_ingredient("3 eggs"), Ingredient("eggs", Fraction(3)))
        self.assertEqual(parse_ingredient("salt"), Ingredient("salt"))

    def test_what_cannot_be_read_is_named_with_its_line(self):
        with self.assertRaises(Problem) as caught:
            parse("# A\nserves: 2\n- 3x eggs\n")
        self.assertEqual(str(caught.exception), "line 3: '3x' is not an amount")
        problems = []
        parse("- 1 egg\n# A\nserves: two\n", problems)
        self.assertEqual([problem.line for problem in problems], [1, 3, 0])
