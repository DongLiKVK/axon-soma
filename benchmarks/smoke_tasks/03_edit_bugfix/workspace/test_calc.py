import unittest
from calc import add


class TestCalc(unittest.TestCase):
    def test_add(self):
        self.assertEqual(add(2, 3), 5)
        self.assertEqual(add(-1, 4), 3)


if __name__ == "__main__":
    unittest.main()
