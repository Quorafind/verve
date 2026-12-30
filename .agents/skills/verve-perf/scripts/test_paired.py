import unittest

from paired import summarize


def row(a, b):
    def run(values):
        return {"visits": [{"load_ms": v} for v in values]}

    return {"A": run(a), "B": run(b)}


class Pairs(unittest.TestCase):
    def test_uses_paired_deltas(self):
        cold, repeat = summarize([
            row((1, 5), (2, 4)),
            row((2, 7), (100, None)),
            row((100, 9), (101, 10)),
        ])
        self.assertEqual(cold["load_ms"]["b"] - cold["load_ms"]["a"], 98)
        self.assertEqual(cold["load_ms"]["paired_delta"], 1)
        self.assertEqual(repeat["load_ms"]["deltas"], [-1, 1])
        self.assertEqual(repeat["load_ms"]["missing"], 1)
        self.assertEqual(repeat["load_ms"]["lower"], 1)

    def test_zero_is_valid_and_missing_is_not_zero(self):
        cold, repeat = summarize([row((0, None), (0, 3))])
        self.assertEqual(cold["load_ms"]["n"], 1)
        self.assertEqual(cold["load_ms"]["lower"], 0)
        self.assertEqual(repeat["load_ms"], dict(n=0, missing=1, missing_a=1, missing_b=0,
                                                 a=None, b=None, paired_delta=None, lower=0, deltas=[]))


if __name__ == "__main__":
    unittest.main()
