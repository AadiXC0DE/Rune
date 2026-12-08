import unittest

from textkit.seq import chunk, dedupe, flatten


class SeqTests(unittest.TestCase):
    def test_chunk_keeps_the_rest(self):
        self.assertEqual(chunk([1, 2, 3, 4, 5], 2), [[1, 2], [3, 4], [5]])

    def test_dedupe_keeps_first_seen_order(self):
        self.assertEqual(dedupe([3, 1, 3, 2, 1]), [3, 1, 2])

    def test_flatten_deeply(self):
        self.assertEqual(flatten([1, [2, [3, [4]]], (5,)]), [1, 2, 3, 4, 5])
