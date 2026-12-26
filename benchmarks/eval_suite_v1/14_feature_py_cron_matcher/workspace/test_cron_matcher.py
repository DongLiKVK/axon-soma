import unittest
from cron_matcher import field_matches


class CronMatcherTest(unittest.TestCase):
    def test_wildcard(self):
        self.assertTrue(field_matches("*", 15))

    def test_literal(self):
        self.assertTrue(field_matches("7", 7))
        self.assertFalse(field_matches("7", 8))


if __name__ == "__main__":
    unittest.main()
