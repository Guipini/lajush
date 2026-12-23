"""The README's badge and pictures against CONTRIBUTORS.md."""
import re
import unittest
from pathlib import Path

ROOT = Path(__file__).parents[1]
PICTURE = re.compile(r'<a href="https://github\.com/([^"/]+)"><img src="https://avatars\.githubusercontent\.com/u/(\d+)\?s=\d+"')


class ContributorTests(unittest.TestCase):
    def test_the_readme_shows_the_people_of_the_list(self):
        listed = PICTURE.findall((ROOT / "CONTRIBUTORS.md").read_text(encoding="utf-8"))
        readme = (ROOT / "README.md").read_text(encoding="utf-8")
        shown = PICTURE.findall(readme)
        self.assertEqual(len(listed), len({name for name, _ in listed}), "an account is listed twice")
        self.assertEqual(len(listed), len({number for _, number in listed}), "two accounts have one picture")
        self.assertTrue(shown)
        self.assertLessEqual(set(shown), set(listed))
        self.assertEqual(re.findall(r'alt="(\d+) contributors" src="https://img\.shields\.io/badge/contributors-(\d+)-', readme), [(str(len(listed)),) * 2])


if __name__ == "__main__":
    unittest.main()
