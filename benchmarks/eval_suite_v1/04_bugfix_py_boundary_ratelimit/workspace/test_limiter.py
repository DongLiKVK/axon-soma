import unittest
from limiter import SlidingWindowLimiter


class BasicLimiterTest(unittest.TestCase):
    def test_single_unit(self):
        lim = SlidingWindowLimiter(capacity=2, window_secs=10)
        self.assertTrue(lim.allow(0))
        self.assertTrue(lim.allow(1))
        self.assertFalse(lim.allow(2))


if __name__ == "__main__":
    unittest.main()
