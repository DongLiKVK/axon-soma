import unittest
from math_ops import mul


class TestMathOps(unittest.TestCase):
    def test_mul(self):
        self.assertEqual(mul(3, 4), 12)
        self.assertEqual(mul(-2, 5), -10)


if __name__ == "__main__":
    unittest.main()
