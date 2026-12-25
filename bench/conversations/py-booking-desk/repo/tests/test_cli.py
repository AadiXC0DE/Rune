import json

from tests.helpers import DeskCase


class CliTests(DeskCase):
    def test_a_booking_is_kept_and_shown(self):
        code, out, _ = self.desk("add", "Oslo", "2026-03-02T09:00", "2026-03-02T10:30", "maria", "Budget")
        self.assertEqual((code, out), (0, "booked Oslo as number 1\n"))
        code, out, _ = self.desk("list")
        self.assertEqual(code, 0)
        self.assertEqual(out.splitlines()[1].split(), ["1", "Oslo", "2026-03-02", "09:00", "10:30", "Budget"])

    def test_an_unknown_room_cannot_be_booked(self):
        code, _, err = self.desk("add", "Paris", "2026-03-02T09:00", "2026-03-02T10:30", "maria", "Budget")
        self.assertEqual(code, 1)
        self.assertIn("Paris", err)

    def test_a_cancelled_booking_is_only_shown_with_all(self):
        self.desk("add", "Oslo", "2026-03-02T09:00", "2026-03-02T10:30", "maria", "Budget")
        self.assertEqual(self.desk("cancel", "1")[0], 0)
        self.assertNotIn("Budget", self.desk("list")[1])
        self.assertIn("Budget (cancelled)", self.desk("list", "--all")[1])
        self.assertEqual(json.loads(self.file.read_text())["bookings"][0]["state"], "cancelled")

    def test_a_booking_is_cancelled_once(self):
        self.desk("add", "Oslo", "2026-03-02T09:00", "2026-03-02T10:30", "maria", "Budget")
        self.desk("cancel", "1")
        code, _, err = self.desk("cancel", "1")
        self.assertEqual(code, 1)
        self.assertIn("cancelled already", err)

    def test_the_price_of_a_booking(self):
        self.desk("add", "Oslo", "2026-03-02T09:00", "2026-03-02T10:30", "maria", "Budget")
        self.assertEqual(self.desk("price", "1")[1], "36.00 EUR\n")

    def test_a_list_is_imported(self):
        path = self.folder / "list.csv"
        path.write_text("room;start;end;who;title\nOslo;2026-03-02T09:00;2026-03-02T10:00;maria;Budget\n"
                        "Paris;2026-03-02T09:00;2026-03-02T10:00;maria;Budget\n")
        code, out, err = self.desk("import", str(path))
        self.assertEqual((code, out), (1, "1 bookings came in, 1 were refused\n"))
        self.assertIn("line 3: there is no room 'Paris'", err)
