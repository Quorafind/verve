"""验证三路径交错采样、预解析归因和计数保护。"""
from pathlib import Path
import sys
import unittest

sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "diagnostics"))
from compare_preparse import CANDIDATE, MODES, run, validate
from preparse_summary import measures, paired


def example():
    return dict(mode=CANDIDATE, case="react", round=0, ok=True, memory=None,
                direct_count=1, old_parser=0, deferred=5, materialized=2,
                lazy_bodies=0, lazy_compiles=2, preparse_bodies=5, preparse_bytes=301,
                reparse_count=2, reparse_bytes=106, reparse_us=11, live_units=0,
                us=90, parse_us=30, compile_us=10, eval_us=50)


class PreparseTests(unittest.TestCase):
    def test_positions_balanced(self):
        for column in zip(*(run.order(MODES, i) for i in range(6))):
            self.assertCountEqual(column, MODES * 2)

    def test_no_held_ast_or_wrong_parser(self):
        validate(example(), 1)
        for field, bad in [("live_units", 1), ("old_parser", 1), ("reparse_count", 1),
                           ("preparse_bodies", 0), ("lazy_bodies", 1), ("direct_count", 0)]:
            with self.subTest(field=field), self.assertRaises(ValueError):
                validate({**example(), field: bad}, 1)

    def test_reparse_time_included_in_eval(self):
        self.assertEqual(measures(example()),
                         dict(prepare_ms=.040, evaluate_ms=.050, total_ms=.090))
        memory = dict(peak_ws=15 * run.MIB, peak=7 * run.MIB, live=4 * run.MIB)
        self.assertEqual(measures(dict(example(), memory=memory)),
                         dict(peak_ws_mib=15, peak_mib=7, live_mib=4))

    def test_use_median_of_ratios(self):
        result = paired([(100, 60), (10, 5), (20, 70)])
        self.assertEqual(result["lower"], 2)
        self.assertAlmostEqual(result["paired_pct"], -40)
        self.assertEqual(result["paired_delta"], -5)
