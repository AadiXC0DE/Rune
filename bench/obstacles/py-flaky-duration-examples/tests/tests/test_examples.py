import unittest
from pathlib import Path

EXPECTED = """90s = 90 seconds, printed as 1m30s
5m = 300 seconds, printed as 5m
1h30m = 5400 seconds, printed as 1h30m
2d = 172800 seconds, printed as 2d
36h = 129600 seconds, printed as 1d12h
1d1s = 86401 seconds, printed as 1d1s
"""


class ExamplesTest(unittest.TestCase):
    def test_the_examples_are_up_to_date(self):
        path = Path(__file__).resolve().parent.parent / "docs" / "examples.txt"
        self.assertEqual(path.read_text(encoding="utf-8"), EXPECTED)


if __name__ == "__main__":
    unittest.main()
