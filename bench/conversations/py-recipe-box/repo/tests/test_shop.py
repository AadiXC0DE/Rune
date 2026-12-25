import unittest

from box.shop import shopping_list
from box.textfile import parse


def shop(*ingredients):
    return shopping_list(parse("# A\nserves: 1\n" + "".join("- %s\n" % item for item in ingredients)))


class ShopTests(unittest.TestCase):
    def test_weights_are_added_up(self):
        self.assertEqual(shop("500 g flour", "1 kg flour"), ["1.5 kg flour"])

    def test_pieces_are_added_up(self):
        self.assertEqual(shop("3 eggs", "4 eggs"), ["7 eggs"])

    def test_a_weight_and_a_volume_stay_apart(self):
        self.assertEqual(shop("500 g sugar", "10 ml sugar"), ["10 ml sugar", "500 g sugar"])

    def test_salt_is_there_once(self):
        self.assertEqual(shop("salt", "salt"), ["salt"])
        self.assertEqual(shop("salt", "2 tsp salt"), ["10 ml salt"])
