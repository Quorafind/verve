import unittest
from unittest.mock import patch

import renderer_gc_heap as heap


def measurements(dead_size=8, *, created=5, delta=1000000, live_size=72, markers=True):
    rows = {}
    output = b""
    for i, phase in enumerate(heap.STAGES):
        size = dict(empty=6, live=live_size, dropped=31, dead=dead_size, dead_back=dead_size+2).get(phase, 32)
        working = heap.MIB * size
        commit = working + 4 * heap.MIB
        rows[phase] = dict(pids=[1, 2], members={2: (commit, working)},
                           renderer_working=working, private=commit + 10 * heap.MIB,
                           working=working + 8 * heap.MIB, job=dict(cpu_ms=i * 10))
        if markers and phase in heap.RESUMES:
            output += f"VERVE_HEAP {phase} 18\r\n".encode()
        count = dict(created=created if i else 5, cycles=10000000 + i * delta)
        with patch.object(heap, "read_cycles", return_value={"2": count}):
            heap.observe(phase, rows, output)
    rows["job"] = dict(peak_commit_bytes=50 * heap.MIB, cpu_ms=110)
    return rows


class HeapTests(unittest.TestCase):
    def test_pair_and_pre_drop_reference(self):
        pairs = [dict(baseline=measurements(12), isolated=measurements())]
        report = heap.report(pairs)
        self.assertIn("| 断开后隐藏 5 s | 渲染器回收专用提交 | 20.00 | 24.00 | 4.00 |", report)
        self.assertIn("| 最终恢复 | 渲染器回收私有工作集 | 18.00 | 22.00 | 4.00 |", report)
        self.assertEqual(pairs[0]["isolated"]["short_back"]["resume_ms"], 18)
        self.assertEqual(pairs[0]["isolated"]["short"]["cycles"], 1000000)
        self.assertEqual(pairs[0]["isolated"]["long"]["cpu_ms"], 10)

    def test_missing_check_or_small_heap(self):
        for options in (dict(markers=False), dict(live_size=53)):
            with self.subTest(options=options), self.assertRaises(ValueError):
                measurements(**options)

    def test_replaced_renderer_or_backwards_counter(self):
        for options in (dict(created=6), dict(delta=-1)):
            with self.subTest(options=options), self.assertRaises(ValueError):
                measurements(**options)
