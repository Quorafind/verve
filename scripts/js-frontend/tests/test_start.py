"""检查旧版二进制的隔离、前端计数和分阶段配对。"""
import argparse
from hashlib import sha256
import json
from pathlib import Path
import sys
import unittest
from unittest.mock import patch

HERE = Path(__file__).resolve().parent
sys.path[:0] = [str(HERE), str(HERE.parent / "diagnostics")]
import compare_start as start
import compare_entry as entry
from compare_reuse import REUSE, run, schedule
from reuse_summary import summarize
from test_reuse import sample


def build_batch(label, reverse=False, memory=0, suite=start):
    modes = suite.MODES[::-1] if reverse else suite.MODES
    args = argparse.Namespace(label=label, rounds=4, memory=memory, cases=["react"],
                              modes=modes, reverse=reverse)
    hashes = {}
    for exe in suite.EXECUTABLES:
        hashes[exe + "-time.exe"] = exe
        if memory:
            hashes[exe + "-memory.exe"] = exe + "-m"
    rows = []
    for measured, i, case, mode in schedule(args):
        row = sample(suite.program(mode, measured)[1], round=i, case=case)
        timing = 70 if mode == suite.MODES[-1] else 80
        row.update(mode=mode, oxc_us=999 if measured else timing, setup_us=7, root_emit_us=3)
        if measured:
            row.update(memory=dict(peak_ws=24 * run.MIB, peak=100, live=90))
        rows.append(row)
    raw = b"\n".join(json.dumps(row).encode() for row in rows)
    meta = dict(args=vars(args), original={"cases": {"react": {"count": 1}}},
                sha256=hashes, raw_sha256=sha256(raw).hexdigest())
    root = run.LAB / "runs" / label
    return {root / "inputs.json": json.dumps(meta).encode(), root / "raw.jsonl": raw,
            root / "summary.json": json.dumps(run.summarize(rows)).encode()}


class StartTests(unittest.TestCase):
    def test_entry_keeps_original_start_and_pairs_memory_separately(self):
        for memory in (True, False):
            control = entry.program(start.START, memory)
            self.assertEqual(control, start.program(start.START, memory))
            exe, command = entry.program(entry.ENTRY, memory)
            self.assertEqual(command, REUSE)
            self.assertNotEqual(exe, control[0])
            self.assertEqual(exe, entry.program("direct-lazy", memory)[0])
        data = build_batch("a", memory=1, suite=entry) | build_batch("b", reverse=True, suite=entry)
        with patch.object(Path, "read_bytes", lambda path: data[path]):
            result = summarize(["a", "b"], entry)["react"]
        pair = result["vs"][entry.ENTRY][start.START]
        self.assertAlmostEqual(pair["oxc_ms"]["paired_delta"], -.01)
        self.assertEqual(pair["oxc_ms"]["pairs"], 8)
        self.assertEqual(pair["peak_ws_mib"]["pairs"], 1)

    def test_entry_requires_no_ast_and_valid_replay(self):
        row = sample(oxc_us=23, setup_us=4, root_emit_us=5) | dict(mode=entry.ENTRY)
        entry.validate(row, 1)
        for changes in (dict(mode=REUSE), dict(live_units=1), dict(old_parser=1),
                        dict(reuse_count=0), dict(root_emit_us=None)):
            with self.subTest(changes=changes), self.assertRaises(ValueError):
                entry.validate(row | changes, 1)

    def test_previous_build_rejects_missing_source_file(self):
        filename = "target/js-front-v1/start/src/main.rs"
        frozen = json.dumps({"sha256": {filename: "old"}}).encode()
        with patch.object(Path, "read_bytes", return_value=frozen), \
                patch.object(start.previous, "fingerprints", return_value={}), \
                self.assertRaisesRegex(ValueError, "main.rs"):
            entry.fingerprints(False)

    def test_separate_binary_and_paired_stages(self):
        for memory in (True, False):
            control, mode = start.program(REUSE, memory)
            candidate, command = start.program(start.START, memory)
            self.assertEqual((mode, command), (REUSE, REUSE))
            self.assertNotEqual(control, candidate)
            self.assertEqual(candidate, start.program("direct-lazy", memory)[0])
        data = build_batch("a", memory=1) | build_batch("b", reverse=True)
        with patch.object(Path, "read_bytes", lambda path: data[path]):
            result = summarize(["a", "b"], start)["react"]
        pair = result["vs"][start.START][REUSE]
        self.assertEqual(pair["oxc_ms"]["pairs"], 8)
        self.assertAlmostEqual(pair["oxc_ms"]["paired_delta"], -.01)
        self.assertEqual(pair["peak_ws_mib"]["pairs"], 1)
        self.assertEqual(result["medians"][start.START]["reuse_pct"], 25.0)

    def test_missing_second_binary_is_rejected(self):
        data = build_batch("a", memory=1)
        path = run.LAB / "runs/a/inputs.json"
        meta = json.loads(data[path])
        del meta["sha256"][start.EXECUTABLES[-1] + "-memory.exe"]
        data[path] = json.dumps(meta).encode()
        with patch.object(Path, "read_bytes", lambda p: data[p]), self.assertRaises(ValueError):
            summarize(["a"], start)

    def test_no_ast_or_fallback_and_valid_stage_timers(self):
        base = sample(oxc_us=100, setup_us=1, root_emit_us=5)
        base["mode"] = start.START
        start.validate(base, 1)
        for changes in (dict(live_units=1), dict(old_parser=1), dict(setup_us=-1),
                        dict(oxc_us=None), dict(reuse_count=0)):
            with self.subTest(changes=changes), self.assertRaises(ValueError):
                start.validate(base | changes, 1)
