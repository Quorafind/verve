"""用五路合成数据验证借用、片段计时和内存配对，不启动性能程序。"""
import argparse
import json
from pathlib import Path
import sys
import unittest
from unittest.mock import patch

sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "diagnostics"))
from compare_fast import FAST, FRAGMENT_TIMES, MODES, fingerprints, run, schedule, validate
from fast_summary import summarize


def sample(mode=FAST, **changes):
    direct = mode != "lazy-lazy"
    indexed = mode in ("direct-index-full", FAST)
    fragment = indexed or mode == "direct-slices"
    row = dict(mode=mode, case="react", round=0, ok=True, memory=None,
               direct_count=int(direct), old_parser=0, live_units=int(mode == "direct-lazy"),
               deferred=9 if direct else 0, materialized=4 if direct else 0,
               lazy_bodies=0 if direct else 10, lazy_compiles=4,
               preparse_bodies=0, preparse_bytes=0, reparse_count=4 if fragment else 0,
               reparse_bytes=175 if fragment else 0, reparse_us=30 if fragment else 0,
               range_deferred=9 if fragment else 0, range_compiles=4 if fragment else 0,
               index_bodies=1 if indexed else 0, index_bytes=24 if indexed else 0,
               skip_bodies=2 if indexed else 0, skip_bytes=150 if indexed else 0,
               borrowed_bytes=175 if mode == FAST else 0, us=90, parse_us=30,
               compile_us=10, eval_us=50, fragment_parse_us=10 if fragment else 0,
               fragment_semantic_us=5 if fragment else 0, fragment_setup_us=2 if fragment else 0)
    row.update(changes)
    return row


def batch(label, reverse=False, memory=0):
    args = argparse.Namespace(label=label, rounds=2, memory=memory, cases=["react"],
                              modes=MODES[::-1] if reverse else MODES, reverse=reverse)
    hashes = {"target/js-front-v1/fast/fast-time.exe": "t"}
    if memory:
        hashes["target/js-front-v1/fast/fast-memory.exe"] = "m"
    meta = dict(args=vars(args), original={"cases": {"react": {"count": 1}}}, sha256=hashes)
    rows = []
    for measured, i, _, mode in schedule(args):
        row = sample(mode, round=i)
        if mode == FAST:
            row.update(fragment_parse_us=8, us=80, eval_us=40)
        if measured:
            row.update(us=90000, fragment_parse_us=9999,
                       memory=dict(peak_ws=(25 - (mode == FAST)) * run.MIB, peak=40, live=30))
        rows.append(row)
    root = run.LAB / "runs" / label
    return {
        root / "inputs.json": json.dumps(meta).encode(),
        root / "raw.jsonl": b"\n".join(json.dumps(row).encode() for row in rows),
        root / "summary.json": json.dumps(run.summarize(rows)).encode(),
    }


class FastTests(unittest.TestCase):
    def test_five_modes_and_full_coverage_of_borrowed_source(self):
        for column in zip(*(run.order(MODES, i) for i in range(10))):
            self.assertCountEqual(column, MODES * 2)
        for mode in MODES:
            validate(sample(mode), 1)
            with self.subTest(mode=mode), self.assertRaises(ValueError):
                validate(sample(mode, borrowed_bytes=174), 1)
        for changed in (dict(borrowed_bytes=0), dict(live_units=1), dict(old_parser=1),
                        dict(preparse_bodies=1), dict(range_compiles=2), dict(skip_bytes=181)):
            with self.subTest(changed=changed), self.assertRaises(ValueError):
                validate(sample(**changed), 1)

    def test_fragment_fields_are_nonnegative_integers(self):
        for field in ("borrowed_bytes", *FRAGMENT_TIMES):
            missing = sample()
            del missing[field]
            for row in (missing, sample(**{field: -1}), sample(**{field: True})):
                with self.subTest(field=field), self.assertRaises(ValueError):
                    validate(row, 1)

    def test_fingerprints_cover_vendor_and_executable(self):
        with patch.object(run, "digest", return_value="hash"), patch.object(Path, "rglob", return_value=[]):
            timing = fingerprints(False)
            memory = fingerprints(True)
        self.assertIn("crates/boa/vendor/oxc_parser/src/fragment.rs", timing)
        self.assertIn("scripts/js-frontend/diagnostics/prepare_fast.py", timing)
        self.assertIn("target/js-front-v1/fast/fast-time.exe", timing)
        self.assertEqual(memory.keys() - timing.keys(), {"target/js-front-v1/fast/fast-memory.exe"})

    def test_reverse_pairs_exclude_instrumented_times_and_nested_costs(self):
        files = batch("a", memory=1) | batch("b", reverse=True)
        with patch.object(Path, "read_bytes", lambda path: files[path]):
            result = summarize(["a", "b"])["react"]
        stats = result["medians"][FAST]
        self.assertEqual((stats["borrowed_bytes"], stats["fragment_parse_us"]), (175, 8))
        self.assertEqual((stats["preparse_deferred"], stats["preparse_compiles"]), (0, 0))
        self.assertEqual(stats["total_ms"], .080)
        vs = result["vs"][FAST]
        self.assertNotIn("fragment_parse_ms", vs["direct-lazy"])
        for mode in ("direct-slices", "direct-index-full"):
            comparison = vs[mode]
            fragment = comparison["fragment_parse_ms"]
            self.assertEqual((fragment["lower"], fragment["pairs"]), (4, 4))
            self.assertAlmostEqual(fragment["paired_pct"], -20)
            self.assertAlmostEqual(comparison["total_ms"]["paired_delta"], -.010)
            self.assertEqual(comparison["peak_ws_mib"]["pairs"], 1)
            self.assertEqual(comparison["peak_ws_mib"]["paired_delta"], -1)

    def test_reject_cross_build_pairs_or_truncated_runs(self):
        files = batch("a", memory=1) | batch("b", memory=1)
        for key, token in (("inputs.json", b': "t"'), ("inputs.json", b': "m"'), ("raw.jsonl", None)):
            path = run.LAB / "runs/b" / key
            raw = files[path]
            bad = raw.replace(token, b': "other"') if token else raw.partition(b"\n")[2]
            changed = {**files, path: bad}
            with patch.object(Path, "read_bytes", lambda p: changed[p]), self.assertRaises(ValueError):
                summarize(["a", "b"])
