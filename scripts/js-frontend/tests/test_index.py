"""用内存样本校验索引复用、预扫描归因及反向配对，无需编译或访问网络。"""
import argparse
import json
from pathlib import Path
import sys
import unittest
from unittest.mock import patch

sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "diagnostics"))
from compare_index import COUNTERS, MODES, run, schedule, validate
from index_summary import summarize


def sample(**changes):
    row = dict(mode="direct-index", case="react", round=0, ok=True, memory=None,
               direct_count=1, old_parser=0, deferred=9, materialized=4, lazy_bodies=0,
               lazy_compiles=4, preparse_bodies=6, preparse_bytes=450, reparse_count=4,
               reparse_bytes=175, reparse_us=11, live_units=0, range_deferred=4,
               range_compiles=2, us=90, parse_us=30, compile_us=10, eval_us=50,
               index_bodies=1, index_bytes=24, skip_bodies=2, skip_bytes=150)
    row.update(changes)
    return row


def batch(label, reverse=False, memory=0):
    modes = ["direct-ranges", "direct-index"]
    args = argparse.Namespace(label=label, rounds=2, memory=memory, cases=["react"],
                              modes=modes[::-1] if reverse else modes, reverse=reverse)
    hashes = {"target/js-front-v1/index/index-time.exe": "time"}
    if memory:
        hashes["target/js-front-v1/index/index-memory.exe"] = "memory"
    meta = dict(args=vars(args), original={"cases": {"react": {"count": 1}}}, sha256=hashes)
    rows = []
    for measured, i, _, mode in schedule(args):
        indexed = mode == "direct-index"
        row = sample(mode=mode, round=i, us=(200 if reverse else 100) - 20 * indexed)
        if not indexed:
            row.update(dict.fromkeys(COUNTERS, 0))
        if measured:
            row.update(us=99999, memory=dict(peak_ws=(25 - indexed) * run.MIB, peak=40, live=30))
        rows.append(row)
    root = run.LAB / "runs" / label
    return {
        root / "inputs.json": json.dumps(meta).encode(),
        root / "raw.jsonl": b"\n".join(json.dumps(row).encode() for row in rows),
        root / "summary.json": json.dumps(run.summarize(rows)).encode(),
    }


class IndexTests(unittest.TestCase):
    def test_positions_balanced(self):
        for column in zip(*(run.order(MODES, i) for i in range(14))):
            self.assertCountEqual(column, MODES * 2)

    def test_repeated_hits_and_empty_index(self):
        validate(sample(), 1)  # 同一条目两次命中，跳过的源码可以大于索引内存。
        validate(sample(skip_bytes=0, skip_bodies=0), 1)
        validate(sample(**dict.fromkeys(COUNTERS, 0)), 1)
        for changes in (dict(index_bodies=0), dict(index_bytes=0), dict(skip_bodies=0),
                        dict(skip_bytes=176), dict(old_parser=1), dict(live_units=1),
                        dict(range_compiles=5), dict(range_deferred=1)):
            with self.subTest(changes=changes), self.assertRaises(ValueError):
                validate(sample(**changes), 1)

    def test_full_parse_index_does_not_count_skips_as_preparse(self):
        row = sample(mode="direct-index-full", preparse_bodies=0, preparse_bytes=0,
                     range_deferred=9, range_compiles=4)
        validate(row, 1)
        for key in ("preparse_bodies", "preparse_bytes"):
            with self.subTest(key=key), self.assertRaises(ValueError):
                validate({**row, key: 1}, 1)

    def test_counter_presence_and_control(self):
        control = sample(mode="direct-ranges", **dict.fromkeys(COUNTERS, 0))
        validate(control, 1)
        for key in COUNTERS:
            missing = sample()
            del missing[key]
            for row in (missing, sample(**{key: -1}), sample(**{key: False}), {**control, key: 1}):
                with self.subTest(key=key, value=row.get(key)), self.assertRaises(ValueError):
                    validate(row, 1)

    def test_reverse_batch_and_separate_memory(self):
        files = batch("a", memory=1) | batch("b", reverse=True)
        with patch.object(Path, "read_bytes", lambda path: files[path]):
            result = summarize(["a", "b"])["react"]
        stats = result["medians"]["direct-index"]
        self.assertEqual((stats["preparse_deferred"], stats["preparse_compiles"]), (5, 2))
        self.assertEqual((stats["index_bodies"], stats["skip_bodies"]), (1, 2))
        comparison = result["vs"]["direct-index"]["direct-ranges"]
        total = comparison["total_ms"]
        self.assertEqual((total["lower"], total["pairs"]), (4, 4))
        self.assertAlmostEqual(total["paired_pct"], -15)
        self.assertAlmostEqual(total["candidate"], .13)
        self.assertEqual(comparison["peak_ws_mib"]["pairs"], 1)
        self.assertEqual(comparison["peak_ws_mib"]["paired_delta"], -1)

    def test_reject_mixed_binaries_missing_samples_and_reused_labels(self):
        files = batch("a", memory=1) | batch("b", memory=1)
        root = run.LAB / "runs/b"
        for key, token in (("inputs.json", b': "time"'), ("inputs.json", b': "memory"'),
                           ("raw.jsonl", None)):
            path = root / key
            original = files[path]
            bad = original.replace(token, b': "other"') if token else original.partition(b"\n")[2]
            changed = {**files, path: bad}
            with patch.object(Path, "read_bytes", lambda p: changed[p]), self.assertRaises(ValueError):
                summarize(["a", "b"])
        with self.assertRaises(ValueError):
            summarize(["a", "A"])
