import unittest
from dedup_cache import DedupTTLCache


class DedupCacheBasicTest(unittest.TestCase):
    def test_cached_single_thread(self):
        calls = 0
        def make():
            nonlocal calls
            calls += 1
            return "v1"
        c = DedupTTLCache(ttl_secs=10.0)
        self.assertEqual(c.get_or_compute("k", make), "v1")
        self.assertEqual(c.get_or_compute("k", make), "v1")
        self.assertEqual(calls, 1)


if __name__ == "__main__":
    unittest.main()
