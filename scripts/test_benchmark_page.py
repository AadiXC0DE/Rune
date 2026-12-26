"""The benchmark page says what the published rounds say."""

import re
import unittest

import benchmark_page as page


class BenchmarkPage(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.data = page.collect()

    def test_the_page_is_up_to_date(self):
        old = page.PAGE.read_text(encoding="utf-8")
        self.assertEqual(old, page.fill(old, self.data), "run scripts/benchmark_page.py")

    def test_the_front_page_is_up_to_date_and_names_no_other_agent(self):
        old = page.FRONT.read_text(encoding="utf-8")
        self.assertEqual(old, page.front(old, self.data), "run scripts/benchmark_page.py")
        shown = page.front(old, self.data).partition('<section id="size">')[2].partition("</section>")[0]
        for name in ("pi", "opencode", "Claude Code"):
            self.assertNotRegex(shown, rf"\b{name}\b")
        for agent in page.started()[1]:
            self.assertIn(f'data-dots="{round(agent["bytes"] / 1e6)}"', shown)

    def test_the_tables_agree_with_the_rows(self):
        for entry in self.data["rounds"]:
            for agent in entry["agents"]:
                with self.subTest(round=entry["id"], agent=agent["name"]):
                    if entry["kind"] == "talks":
                        lanes = [lane["messages"] for talk in self.data["talks"] for lane in talk["lanes"]
                                 if lane["agent"] == agent["name"]]
                        done = [message[0] for lane in lanes for message in lane]
                        self.assertEqual((sum(done), len(done)), (agent["done"], agent["of"]))
                        cost = sum(message[1] for lane in lanes for message in lane) / len(lanes)
                        self.assertAlmostEqual(cost, agent["cost"], delta=agent["cost"] * 0.02)
                    elif entry["id"] != "projects":
                        # That round leaves out a block that was cut off, and says so.
                        done = [run[2] for task in self.data["runs"][entry["id"]] for run in task["runs"]
                                if run[0] == agent["name"]]
                        self.assertEqual((sum(done), len(done)), (agent["done"], agent["of"]))

    def test_links_of_the_page_lead_to_files_that_are_there(self):
        text = page.PAGE.read_text(encoding="utf-8")
        linked = re.findall(r'href="https://github\.com/AadiXC0DE/Rune/(?:blob|tree)/main/([^"#]+)', text)
        self.assertGreater(len(linked), 5)
        for path in linked:
            self.assertTrue((page.ROOT / path).exists(), path)


if __name__ == "__main__":
    unittest.main()
