"""Tests for the calculator module (demo project for the automaton manual test).

Run directly:  python3 test_calculator.py
Exit code 0 when every test passes, 1 otherwise — so it doubles as the
command gate's success signal.
"""

import unittest

from calculator import average


class TestAverage(unittest.TestCase):
    def test_average_of_three(self):
        self.assertEqual(average([1, 2, 3]), 2.0)

    def test_average_of_two(self):
        self.assertEqual(average([2, 4]), 3.0)

    def test_average_with_negative(self):
        self.assertEqual(average([-1, 1]), 0.0)

    def test_empty_returns_zero(self):
        self.assertEqual(average([]), 0.0)


if __name__ == "__main__":
    unittest.main()