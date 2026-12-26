import unittest
from ledger import post_entry, render_entries


class LedgerTest(unittest.TestCase):
    def test_post_and_render(self):
        book = []
        post_entry(book, "cash", 10.5)
        self.assertEqual(render_entries(book), ["cash: 10.50"])


if __name__ == "__main__":
    unittest.main()
