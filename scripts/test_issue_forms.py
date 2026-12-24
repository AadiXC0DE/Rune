"""Checks the issue forms against what GitHub accepts, so a wrong one is not dropped unseen.

    python3 -m unittest discover -s scripts -p 'test_issue_forms.py'
"""

import unittest
from pathlib import Path

try:
    import yaml  # type: ignore
except ImportError:  # pragma: no cover - depends on the machine
    yaml = None

FORMS = Path(__file__).resolve().parents[1] / ".github/ISSUE_TEMPLATE"


@unittest.skipIf(yaml is None, "PyYAML is not installed")
class FormTests(unittest.TestCase):
    def test_every_form_is_one_github_shows(self):
        names = sorted(path.name for path in FORMS.iterdir())
        self.assertEqual(names, ["bug.yml", "config.yml", "provider.yml"])
        for name in ("bug.yml", "provider.yml"):
            form = yaml.safe_load((FORMS / name).read_text(encoding="utf-8"))
            self.assertLessEqual(set(form), {"name", "description", "title", "labels", "assignees", "body"}, name)
            self.assertTrue(form["name"] and form["description"], name)
            fields = [field for field in form["body"] if field["type"] != "markdown"]
            ids = [field["id"] for field in fields]
            self.assertEqual(len(ids), len(set(ids)), name)
            for field in fields:
                self.assertIn(field["type"], ("input", "textarea", "dropdown"), name)
                self.assertTrue(field["attributes"]["label"], name)
                self.assertIn(field.get("validations", {}).get("required", False), (True, False), name)
                if field["type"] == "dropdown":
                    # An unquoted Yes would be a truth value, which GitHub refuses.
                    self.assertTrue(all(isinstance(option, str) for option in field["attributes"]["options"]), name)
            self.assertTrue(fields[0]["id"] == "version" and fields[0]["validations"]["required"], name)

    def test_the_other_choices(self):
        config = yaml.safe_load((FORMS / "config.yml").read_text(encoding="utf-8"))
        self.assertIs(config["blank_issues_enabled"], True)
        for link in config["contact_links"]:
            self.assertEqual(set(link), {"name", "url", "about"})
            self.assertTrue(link["url"].startswith("https://"))


if __name__ == "__main__":
    unittest.main()
