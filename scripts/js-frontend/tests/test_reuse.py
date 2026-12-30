"""只用合成样本验证语义复用、计时和内存配对。"""
import argparse
from hashlib import sha256
import json
from pathlib import Path
import sys
import unittest
from unittest.mock import patch

HERE = Path(__file__).resolve().parent
sys.path[:0] = [str(HERE), str(HERE.parent / "diagnostics")]
from compare_reuse import FAST, MODES, REUSE, fingerprints, run, schedule, validate
from reuse_summary import summarize
from test_fast import sample as fast_sample


def sample(mode=REUSE, **changes):
    row = fast_sample(FAST if mode == REUSE else mode)
    row.update(mode=mode, reuse_count=1 if mode == REUSE else 0,
               reuse_bytes=256 if mode == REUSE else 0)
    row.update(changes)
    return row


def batch(label, reverse=False, memory=0):
    args = argparse.Namespace(label=label, rounds=2, memory=memory, cases=["react"],
                              modes=MODES[::-1] if reverse else MODES, reverse=reverse)
    hashes = {"target/js-front-v1/reuse/reuse-time.exe": "t"}
    if memory:
        hashes["target/js-front-v1/reuse/reuse-memory.exe"] = "m"
    rows = []
    for measured, i, _, mode in schedule(args):
        row = sample(mode, round=i)
        if mode == REUSE:
            row.update(us=80, eval_us=40, fragment_semantic_us=2, reuse_count=1 + 2 * i)
        if measured:
            row.update(us=90000, fragment_semantic_us=9999,
                       memory=dict(peak_ws=(25 + (mode == REUSE)) * run.MIB, peak=40, live=30))
        rows.append(row)
    raw = b"\n".join(json.dumps(row).encode() for row in rows)
    meta = dict(args=vars(args), original={"cases": {"react": {"count": 1}}},
                sha256=hashes, raw_sha256=sha256(raw).hexdigest())
    root = run.LAB / "runs" / label
    return {
        root / "inputs.json": json.dumps(meta).encode(), root / "raw.jsonl": raw,
        root / "summary.json": json.dumps(run.summarize(rows)).encode(),
    }


class ReuseTests(unittest.TestCase):
    def test_rotation_and_control_modes(self):
        for column in zip(*(run.order(MODES, n) for n in range(8))):
            self.assertCountEqual(column, MODES * 2)
        for mode in MODES:
            validate(sample(mode), 1)
            if mode != REUSE:
                for key in ("reuse_count", "reuse_bytes"):
                    with self.subTest(mode=mode, key=key), self.assertRaises(ValueError):
                        validate(sample(mode, **{key: 1}), 1)

    def test_partial_and_complete_semantic_reuse(self):
        for count in (1, 4):
            validate(sample(reuse_count=count), 1)
        for changed in (dict(reuse_count=0), dict(reuse_count=5), dict(reuse_bytes=0),
                        dict(old_parser=1), dict(live_units=1), dict(borrowed_bytes=174)):
            with self.subTest(changed=changed), self.assertRaises(ValueError):
                validate(sample(**changed), 1)
        for field in ("reuse_count", "reuse_bytes"):
            missing = sample()
            del missing[field]
            for row in (missing, sample(**{field: -1}), sample(**{field: True})):
                with self.subTest(field=field), self.assertRaises(ValueError):
                    validate(row, 1)

    def test_timing_and_memory_fingerprints(self):
        with patch.object(run, "digest", return_value="hash"), patch.object(Path, "rglob", return_value=[]):
            timing = fingerprints(False)
            memory = fingerprints(True)
        self.assertIn("scripts/js-frontend/diagnostics/prepare_reuse.py", timing)
        self.assertIn("target/js-front-v1/reuse/reuse-time.exe", timing)
        self.assertEqual(memory.keys() - timing.keys(), {"target/js-front-v1/reuse/reuse-memory.exe"})

    def test_reverse_pairs_and_coverage_exclude_memory_times(self):
        files = batch("a", memory=1) | batch("b", reverse=True)
        with patch.object(Path, "read_bytes", lambda path: files[path]):
            result = summarize(["a", "b"])["react"]
        stats = result["medians"][REUSE]
        self.assertEqual((stats["reuse_pct"], stats["semantic_rebuilds"]), (50, 2))
        self.assertEqual((stats["reuse_bytes"], stats["reuse_mib"]), (256, 256 / run.MIB))
        comparison = result["vs"][REUSE][FAST]
        semantic = comparison["fragment_semantic_ms"]
        self.assertEqual((semantic["lower"], semantic["pairs"]), (4, 4))
        self.assertAlmostEqual(semantic["paired_pct"], -60)
        self.assertAlmostEqual(comparison["total_ms"]["paired_delta"], -.010)
        self.assertEqual(comparison["peak_ws_mib"]["pairs"], 1)
        self.assertEqual(comparison["peak_ws_mib"]["paired_delta"], 1)

    def test_reject_cross_build_pairs_and_truncation(self):
        files = batch("a", memory=1) | batch("b", memory=1)
        for key, token in (("inputs.json", b': "t"'), ("inputs.json", b': "m"'), ("raw.jsonl", None)):
            path = run.LAB / "runs/b" / key
            raw = files[path]
            bad = raw.replace(token, b': "other"') if token else raw.partition(b"\n")[2]
            changed = {**files, path: bad}
            with patch.object(Path, "read_bytes", lambda p: changed[p]), self.assertRaises(ValueError):
                summarize(["a", "b"])

    def test_raw_digest_and_order_checked_separately(self):
        files = batch("a")
        root = run.LAB / "runs/a"
        lines = files[root / "raw.jsonl"].splitlines()
        lines[0], lines[1] = lines[1], lines[0]
        raw = b"\n".join(lines)
        files[root / "raw.jsonl"] = raw
        with patch.object(Path, "read_bytes", lambda p: files[p]):
            with self.assertRaisesRegex(ValueError, "逐轮记录指纹"):
                summarize(["a"])
            meta = json.loads(files[root / "inputs.json"])
            meta["raw_sha256"] = sha256(raw).hexdigest()
            files[root / "inputs.json"] = json.dumps(meta).encode()
            with self.assertRaisesRegex(ValueError, "采样顺序"):
                summarize(["a"])
