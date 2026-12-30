import json
import unittest

from renderer_hibernate import MIB, STAGES, cycle_delta, observe, report
from renderer_windows import check_stage, working_sets


RESTORED = b"VERVE_RESTORED 1 5 32\r\nVERVE_RESTORED 2 5 25\r\n"


def sample(phase, size):
    pids = list(range(1, STAGES[phase] + 2))
    members = {}
    for pid in pids:
        resident = 20 if pid == 1 else size
        if pid == 6 and phase in ("cold", "cold_again"):
            resident = 21
        members[pid] = ((resident + 1) * MIB, resident * MIB)
    row = dict(pids=pids, members=members, host=members[1][0],
               private=sum(x[0] for x in members.values()))
    row.update(working_sets(row))
    return row


def measurements(cold_size=6, markers=RESTORED):
    rows = {}
    for phase, size in zip(STAGES, (5, 21, cold_size, 21, cold_size, 21, 21), strict=True):
        rows[phase] = sample(phase, size)
        observe(phase, rows, markers)
    rows["job"] = dict(peak_commit_bytes=130 * MIB, cpu_ms=500)
    return rows


class HibernateTests(unittest.TestCase):
    def test_cycle_deltas_require_same_four_live_renderers(self):
        start = {str(i): dict(created=i, cycles=i) for i in range(4)}
        end = {str(i): dict(created=i, cycles=i + 10) for i in range(4)}
        self.assertEqual(cycle_delta(start, end), 40)
        for bad in [dict(created=9, cycles=11), dict(created=1, cycles=0)]:
            with self.assertRaises(ValueError):
                cycle_delta(start, {**end, "1": bad})
        end.pop("2")
        with self.assertRaises(ValueError):
            cycle_delta(start, end)

    def test_isolated_control_and_paired_reductions(self):
        result = measurements()
        self.assertEqual(result["cold"]["released_working"], 60 * MIB)
        self.assertEqual(result["cold"]["released_default_private"], 60 * MIB)
        self.assertEqual(result["cold_again"]["window_working"]["5"], 21 * MIB)
        self.assertEqual(result["awake"]["resume_ms"], 32)
        self.assertEqual(result["awake_again"]["checked_windows"], 5)
        self.assertEqual(result["awake_again"]["resume_ms"], 25)
        self.assertEqual(result["closed"]["window_private"], {"1": 22 * MIB})
        pairs = [dict(baseline=measurements(21), isolated=result)]
        replay = report(json.loads(json.dumps(pairs)))
        self.assertIn("| 首次隐藏 | 前四窗回收私有工作集 | 0.00 | 60.00 | 60.00 |", replay)
        self.assertIn("| 再次隐藏 | 整树专用提交 | 131.00 | 71.00 | -60.00 |", replay)

    def test_working_set_has_to_grow_before_release(self):
        rows = dict(empty=sample("empty", 5), written=sample("written", 6))
        with self.assertRaisesRegex(ValueError, "实际驻留"):
            observe("written", rows, b"")
        rows["cold"] = sample("cold", 8)
        rows["cold"]["working"] = None
        with self.assertRaisesRegex(ValueError, "缺少完整"):
            observe("cold", rows, b"")

    def test_incomplete_validation_is_not_a_success(self):
        for text in (b"", RESTORED.splitlines(keepends=True)[0], RESTORED * 2,
                     RESTORED.replace(b"1 5", b"1 4"), RESTORED.replace(b"2 5", b"1 5")):
            with self.subTest(text=text), self.assertRaisesRegex(ValueError, "两轮五窗"):
                measurements(markers=text)

    def test_replacement_renderer_is_rejected(self):
        with self.assertRaisesRegex(ValueError, "更换"):
            check_stage("awake", [1, 7, 3, 4, 5, 6], 1, [1, 2, 3, 4, 5, 6], True, STAGES)


if __name__ == "__main__":
    unittest.main()
