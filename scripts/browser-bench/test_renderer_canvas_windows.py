import json
import unittest

from renderer_canvas_windows import COLORS, MIB, STAGES, observe, report, verify


def output(phase, change=None):
    records = []
    for i, color in enumerate(COLORS):
        page = dict(draft=True, original=True, size=[1920, 1080], top=color,
                    bottom=[230, 147, 35, 255], changes=[True, False] if phase == "awake" else [])
        if i == 1 and change:
            page.update(change)
        records.append(f"VERVE_CANVAS {phase} {i} 10 {20+i} 2 {json.dumps(page)}\r\n")
    return "".join(records).encode()


def run(single):
    rows = {}
    for phase, working, cpu in zip(STAGES, [40, 22, 43], [100, 140, 250], strict=True):
        rows[phase] = dict(pids=[9] * 4 if single else [9, 11, 12, 13], working=working * MIB,
                           private=(working + 3) * MIB, host_working=(working if single else 10) * MIB,
                           renderer_working=None if single else (working - 10) * MIB,
                           job=dict(cpu_ms=cpu))
        observe(phase, rows, b"" if phase == "hidden" else output(phase))
    rows["job"] = dict(cpu_ms=260, peak_commit_bytes=50 * MIB)
    return rows


class CanvasWindowsTests(unittest.TestCase):
    def test_rejects_lost_pixels_identity_selection_and_visibility(self):
        self.assertEqual(len(verify("ready", output("ready"))), 3)
        for change in (dict(top=COLORS[0]), dict(bottom=[0] * 4), dict(size=[768, 432]),
                       dict(draft=False), dict(original=False), dict(changes=[])):
            with self.subTest(change=change), self.assertRaises(ValueError):
                verify("awake", output("awake", change))

    def test_rejects_duplicate_missing_or_invalid_captures(self):
        raw = output("awake")
        for bad in (raw + raw, b"", raw.replace(b"10 20 2", b"10 20 0"),
                    raw.replace(b"10 20 2", b"30 20 2"), raw.replace(b"awake 1 ", b"awake 2 ")):
            with self.assertRaises(ValueError):
                verify("awake", bad)

    def test_tree_deltas_and_unattributed_single_process(self):
        single, isolated = run(True), run(False)
        self.assertEqual(single["hidden"]["released_working"], 18 * MIB)
        self.assertEqual(isolated["hidden"]["released_private"], 18 * MIB)
        self.assertEqual(isolated["awake"]["all_pixels_ms"], 22)
        self.assertEqual(isolated["awake"]["cpu_ms"], 110)
        text = report([dict(baseline=single, isolated=isolated)])
        self.assertIn("| 隐藏 | 宿主驻留 MiB | – | 10.00 | – |", text)
        self.assertIn("| 显示 | 渲染器合计驻留 MiB | – | 30.00 | – |", text)
        self.assertIn("| 恢复 | 整树 CPU ms | 110.00 | 110.00 | 0.00 |", text)
        text = report([dict(baseline=isolated, isolated=isolated)])
        self.assertIn("| 隐藏 | 宿主驻留 MiB | 10.00 | 10.00 | 0.00 |", text)
