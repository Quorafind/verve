"""预解析摘要与已完整解析区间的计数必须可拆分，跨轮和跨程序数据不能混算。"""
from pathlib import Path
import sys
import unittest

sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "diagnostics"))
from compare_ranges import MODES, run, validate
from range_summary import medians


def sample(**overrides):
    row = dict(mode="direct-ranges", case="react", round=0, ok=True, memory=None,
               direct_count=1, old_parser=0, deferred=9, materialized=4, lazy_bodies=0,
               lazy_compiles=4, preparse_bodies=6, preparse_bytes=450, reparse_count=4,
               reparse_bytes=175, reparse_us=11, live_units=0, range_deferred=4,
               range_compiles=2, us=90, parse_us=30, compile_us=10, eval_us=50)
    row.update(overrides)
    return row


class RangeTests(unittest.TestCase):
    def test_balanced_positions(self):
        orders = [run.order(MODES, n) for n in range(10)]
        for column in zip(*orders):
            self.assertCountEqual(column, MODES * 2)

    def test_distinguish_deferred_from_scanned(self):
        row = sample()
        validate(row, 1)
        stats = medians("react", "direct-ranges", [row])
        self.assertEqual(stats["preparse_deferred"], 5)
        self.assertEqual(stats["preparse_compiles"], 2)
        self.assertEqual(stats["total_ms"], .09)
        self.assertEqual(stats["prepare_ms"], .04)
        for change in (dict(range_compiles=0), dict(range_compiles=5), dict(reparse_count=3),
                       dict(range_deferred=2), dict(live_units=1), dict(old_parser=1)):
            with self.subTest(change=change), self.assertRaises(ValueError):
                validate(sample(**change), 1)

    def test_pure_slices_cannot_contain_summaries(self):
        row = sample(mode="direct-slices", preparse_bodies=0, preparse_bytes=0,
                     range_deferred=9, range_compiles=4)
        validate(row, 1)
        for change in (dict(preparse_bodies=1), dict(preparse_bytes=1),
                       dict(range_deferred=8), dict(range_compiles=3)):
            with self.subTest(change=change), self.assertRaises(ValueError):
                validate({**row, **change}, 1)

    def test_preparse_baseline_has_no_range_compiles(self):
        row = sample(mode="direct-preparse", preparse_bodies=9, range_deferred=0, range_compiles=0)
        validate(row, 1)
        with self.assertRaises(ValueError):
            validate({**row, "range_compiles": 1}, 1)
