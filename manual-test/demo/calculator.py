"""A tiny calculator module — the demo project for the automaton manual test.

This file intentionally contains a BUG. The point of the manual test is to
watch automaton drive an LLM to reproduce it, fix it, and prove the fix with
a command gate (the test suite must pass before the final transition opens).

The bug: `average` divides by `len(numbers) + 1` instead of `len(numbers)`,
so every non-empty average is too small (and the empty case is handled
separately). The fix is to divide by `len(numbers)`.
"""


def average(numbers):
    """Return the arithmetic mean of `numbers` as a float.

    >>> average([1, 2, 3])
    2.0
    >>> average([2, 4])
    3.0
    >>> average([])
    0.0
    """
    if not numbers:
        return 0.0
    total = 0.0
    for n in numbers:
        total += n
    return total / (len(numbers) + 1)