"""不启动浏览器。Windows 集成测试只运行短时合成 Python 程序。"""

from contextlib import ExitStack
import io
import json
from pathlib import Path
import sys
import tempfile
from time import perf_counter
import unittest
from unittest.mock import Mock

import renderer_samples as samples


class SampleTests(unittest.TestCase):
    def test_host_counters_follow_job_boundaries_without_replacing_job_totals(self):
        rows = [(40, (10000, 6000), None), (40, (20000, 9000), None), (20, (31000, 11000), None)]
        host = [(5000, 4000), (9000, 8000), (10000, 8000)]
        trace = samples.report(rows, [(1, 1), (2, 2)], 0, 0, host_cpu=host)
        samples.finish(trace, dict(cpu_ms=5.1, user_ms=3.7, kernel_ms=1.4))
        stages = [*trace["visits"], trace["tail"]]
        self.assertEqual([row["host_cpu_ms"] for row in stages], [0.9, 0.8, 0.1])
        self.assertEqual([row["host_user_ms"] for row in stages], [0.5, 0.4, 0.1])
        self.assertEqual([row["host_kernel_ms"] for row in stages], [0.4, 0.4, 0.0])
        self.assertEqual([row["kernel_ms"] for row in stages], [0.6, 0.3, 0.5])
        for incomplete in [None, host[:-1], [host[0], (9000, 3999), host[-1]]]:
            row = samples.report(rows, [(1, 1), (2, 2)], 0, 0, host_cpu=incomplete)["visits"][1]
            self.assertIsNone(row["host_cpu_ms"])
            self.assertEqual(row["cpu_ms"], 1.3)
        partial = samples.report(rows, [(1, 1)], 0, 0, host_cpu=host)
        self.assertIsNone(partial["visits"][1]["host_cpu_ms"])
        self.assertIsNone(partial["tail"]["host_cpu_ms"])

    def test_markers_need_complete_lines_and_exact_prefix(self):
        stream = io.BytesIO()
        reader = samples.markers(stream)

        def append(data):
            pos = stream.tell()
            stream.write(data)
            stream.seek(pos)
            return next(reader)

        self.assertEqual(append(b"not [check] pass=1\n[check] pass=10\n"), [])
        self.assertEqual(append(b"[check] pas"), [])
        self.assertEqual(append(b"s=1 abc\r"), [])
        self.assertEqual(append(b"\n"), [1])
        self.assertEqual(append(b"x" * 9000 + b"[check] pass=1\n[check] pass=2\n"), [2])
        self.assertEqual(next(reader), [])

    def test_never_accumulates_individual_process_peaks(self):
        win = Mock()
        win.open.side_effect = lambda access, inherit, pid: pid
        win.wait.return_value = samples.WAIT_TIMEOUT
        win.memory_usage.side_effect = [
            dict(private_bytes=p, private_working_set_bytes=w)
            for p, w in [(300, 20), (10, 5), (11, 6), (400, 15)]
        ]

        def member(handle, job, answer):
            answer._obj.value = True
            return True

        a, b = [samples.memory(win, member, 100, (1, 2)) for _ in range(2)]
        self.assertEqual(win.close.call_count, 4)
        rows = [(1, 10, a), (44, 15, b), (52, 20, (20, None)), (4, 23, None)]
        result = samples.report(rows, [(1, 2), (2, 3)], 0, 0)
        first, again = result["visits"]
        self.assertEqual(first["peak_private_bytes"], 411)
        self.assertEqual(first["peak_private_working_set_bytes"], 25)
        self.assertEqual(first["max_interval_ms"], 52)
        self.assertIsNone(again["peak_private_working_set_bytes"])
        self.assertEqual([row["cpu_ms"] for row in [first, again, result["tail"]]], [15, 5, 3])
        self.assertEqual(result["tail"]["samples"], 0)
        self.assertEqual(result["skipped_samples"], 0)

    def test_job_faults_include_descendants_and_reject_regression(self):
        rows = [(40, i, None) for i in range(1, 6)]
        for values, total, expected in [
            ([1, 5, 5, 5, 6], 8, [5, 0, 3]),
            ([1, 5, 2, 7, 8], 9, [5, None, 2]),
            ([1, 5, 6, 7, 9], 8, [5, 2, None]),
        ]:
            trace = samples.report(rows, [(1, 2), (2, 4)], 0, 1, job_faults=values)
            stats = dict(cpu_ms=6, job_faults=total)
            samples.finish(trace, stats)
            self.assertEqual([r["job_faults"] for r in [*trace["visits"], trace["tail"]]], expected)
            self.assertEqual(stats.get("job_faults_regressed", False), None in expected)
            self.assertEqual(stats["job_faults"], None if None in expected else total)
        trace = samples.report(rows, [(1, 2), (2, 2)], 0, 1, job_faults=values)
        samples.finish(trace, dict(cpu_ms=6, job_faults=12))
        self.assertIsNone(trace["tail"]["job_faults"])

    def test_job_peak_keeps_startup_and_stops_before_the_marker_tick(self):
        rows = [(180, 10, None), (40, 20, (4, 2)), (40, 30, (5, 3)), (8, 35, None)]
        trace = samples.report(rows, [(1, 2), (2, 3)], 0, 0, job_peaks=[50, 60, 70, 80])
        first, again = trace["visits"]
        self.assertFalse(first["memory_comparable"])
        self.assertEqual(first["job_peak_commit_bytes"], 60)
        self.assertEqual(again["job_peak_commit_bytes"], 70)
        self.assertEqual(first["peak_private_bytes"], 4)
        # 两条标记落在同一轮时不推测第二次访问的终点。
        trace = samples.report(rows, [(1, 2), (2, 2)], 0, 0, job_peaks=[50, 60, 70, 80])
        self.assertIsNone(trace["visits"][1]["job_peak_commit_bytes"])

    def test_missing_memory_extends_gaps_without_losing_cpu_or_measured_peak(self):
        rows = [(40, i, (i * 10, i) if i in (1, 5, 6, 7) else None) for i in range(1, 9)]
        result = samples.report(rows, [(1, 5), (2, 7)], 0, 0)
        first, repeat = result["visits"]
        self.assertEqual(first["cpu_samples"], 5)
        self.assertEqual(first["samples"], 2)
        self.assertEqual(first["skipped_samples"], 3)
        self.assertEqual(first["max_interval_ms"], 40)
        self.assertEqual(first["max_memory_interval_ms"], 160)
        self.assertEqual((first["first_blind_ms"], first["last_blind_ms"]), (40, 40))
        self.assertFalse(first["memory_comparable"])
        self.assertEqual(first["peak_private_bytes"], 50)
        self.assertTrue(repeat["memory_comparable"])
        self.assertEqual(repeat["skipped_samples"], 0)
        self.assertEqual(repeat["max_memory_interval_ms"], 40)
        tail = result["tail"]
        self.assertFalse(tail["memory_comparable"])
        self.assertEqual(tail["skipped_samples"], 0)
        self.assertEqual(tail["max_memory_interval_ms"], 40)
        self.assertEqual(result["skipped_samples"], 3)
        samples.finish(result, dict(cpu_ms=9))
        self.assertEqual([part["cpu_ms"] for part in (first, repeat, tail)], [5, 2, 2])
        self.assertTrue(all(part["user_ms"] is part["kernel_ms"] is None for part in (first, repeat, tail)))
        self.assertTrue(all(part["available"] for part in (first, repeat, tail)))

    def test_boundary_gaps_include_marker_delay_without_borrowing_next_reading(self):
        hit = (100, 50)
        rows = [(41, 1, None), (42, 2, hit), (43, 3, hit), (44, 4, None),
                (45, 5, None), (46, 6, hit), (47, 7, hit), (48, 8, None),
                (49, 9, None), (50, 10, None)]
        result = samples.report(rows, [(1, 4), (2, 8)], 0, 0)
        first, repeat = result["visits"]
        self.assertEqual((first["first_blind_ms"], first["last_blind_ms"]), (83, 89))
        self.assertEqual((repeat["first_blind_ms"], repeat["last_blind_ms"]), (91, 97))
        self.assertEqual([row["skipped_samples"] for row in (first, repeat, result["tail"])], [2, 2, 1])
        self.assertEqual(result["tail"]["max_memory_interval_ms"], 99)
        self.assertFalse(result["tail"]["memory_comparable"])
        self.assertEqual(result["skipped_samples"], 5)

    def test_threshold_at_first_last_and_internal_gap(self):
        hit = (10, None)
        for delays in ((120, 40, 40), (40, 120, 40), (40, 40, 120)):
            with self.subTest(delays=delays):
                rows = [(ms, i, hit) for i, ms in enumerate(delays)]
                part = samples.segment(rows, 0, 2)
                self.assertTrue(part["memory_comparable"])
                self.assertIsNone(part["peak_private_working_set_bytes"])
                rows[delays.index(120)] = (120.001, 1, hit)
                part = samples.segment(rows, 0, 2)
                self.assertFalse(part["memory_comparable"])
                self.assertEqual(part["max_memory_interval_ms"], 120.001)
        for count in (0, 1):
            rows = [(40, i, hit if i < count else None) for i in range(2)]
            part = samples.segment(rows, 0, 2)
            self.assertFalse(part["memory_comparable"])
            self.assertTrue(part["available"])
            self.assertEqual(part["skipped_samples"], 2 - count)

    def test_drop_round_on_unverified_membership(self):
        win = Mock()
        win.open.return_value = 8
        self.assertIsNone(samples.memory(win, lambda *_: True, 100, [8]))
        win.memory_usage.assert_not_called()
        win.close.assert_called_once_with(8)

    def test_incomplete_and_ambiguous_segments(self):
        rows = [(2, 4, (80, 40)), (42, 11, (150, 42)), (32, 16, None)]
        for markers in ([], [(1, 1)], [(2, 1)], [(1, 1), (2, 1)], [(1, 1), (1, 2)]):
            report = samples.report(rows, markers, samples.WAIT_TIMEOUT, 1)
            for section in (report["visits"][1], report["tail"]):
                self.assertFalse(section["available"])
                self.assertIsNone(section["cpu_ms"])
                self.assertIsNone(section["peak_private_bytes"])
                self.assertFalse(section["memory_comparable"])
                self.assertIsNone(section["max_memory_interval_ms"])

    def test_final_accounting_keeps_startup_and_only_extends_cpu(self):
        rows = [(86, (100001, 21150), (80, 40)), (42, (140000, 60000), (150, 42)),
                (32, (160000, 80000), None)]
        stats = dict(cpu_ms=31.0142, user_ms=21.0001, kernel_ms=10.0141)
        result = samples.report(rows, [(1, 1), (2, 2)], 0, 1)
        samples.finish(result, stats)
        first, again = result["visits"]
        parts = [first, again, result["tail"]]
        self.assertEqual([part["user_ms"] for part in parts], [10.0001, 3.9999, 7.0001])
        self.assertEqual([part["kernel_ms"] for part in parts], [2.115, 3.885, 4.0141])
        for key, total in stats.items():
            self.assertAlmostEqual(sum(part[key] for part in parts), total)
        self.assertEqual(first["max_interval_ms"], 86)
        self.assertEqual(first["cpu_ms"], 12.1151)
        self.assertEqual(again["cpu_ms"], 7.8849)
        self.assertEqual(result["tail"]["cpu_ms"], 11.0142)
        self.assertIsNone(result["tail"]["peak_private_bytes"])
        self.assertEqual(result["tail"]["active_at_exit"], 1)
        for markers in ([(1, 0), (2, 2)], [(1, 1), (2, 1)], [(1, 1)]):
            result = samples.report(rows, markers, 0, 1)
            samples.finish(result, stats)
            self.assertIsNone(result["visits"][1]["cpu_ms"])
            self.assertFalse(result["tail"]["available"])
            self.assertIsNone(result["tail"]["cpu_ms"])
            self.assertIsNone(result["tail"]["kernel_ms"])
            self.assertIsNone(result["tail"]["user_ms"])

    def test_reject_backwards_classification_and_inconsistent_final_total(self):
        rows = [(40, (10000, 5000), None), (40, (20000, 6000), None), (20, (30000, 7000), None)]
        for stats in (dict(user_ms=3, kernel_ms=0.8, cpu_ms=3.8001),
                      dict(user_ms=4, kernel_ms=0.6999, cpu_ms=4.6999)):
            result = samples.report(rows, [(1, 1), (2, 2)], 0, 1)
            samples.finish(result, stats)
            self.assertFalse(result["tail"]["available"])
            for key in stats:
                self.assertIsNone(result["tail"][key])
        rows[1] = (40, (20000, 4999), None)
        result = samples.report(rows, [(1, 1), (2, 2)], 0, 1)
        self.assertFalse(result["visits"][1]["available"])
        self.assertIsNone(result["visits"][1]["cpu_ms"])

    @unittest.skipUnless(sys.platform == "win32", "Windows Job")
    def test_synthetic_process(self):
        from github_home import WindowsJob, checked

        code = """
import sys, time
data = bytearray(512 * 1024)
for visit in (1, 2):
    time.sleep(.32)
    print('[check] pass=%d discarded-text' % visit, file=sys.stderr, flush=True)
time.sleep(.18)
"""
        with tempfile.TemporaryDirectory() as directory, ExitStack() as stack:
            api = WindowsJob()
            job = checked(api.create_job(None, None))
            stack.callback(api.close, job)
            folder = Path(directory)
            out = stack.enter_context((folder / "stdout").open("xb"))
            err = stack.enter_context((folder / "stderr").open("xb"))
            child = api.spawn(job, folder, [sys.executable, "-I", "-B", "-c", code], out, err)
            stack.callback(api.close, child.process)
            # 超时原样返回，不能中断进程，后续仍能完整读取两个标记。
            status, partial = samples.observe(api, job, child, err, perf_counter())
            self.assertEqual(status, samples.WAIT_TIMEOUT)
            self.assertFalse(partial["tail"]["available"])
            status, result = samples.observe(api, job, child, err, perf_counter() + 10)
            self.assertEqual(status, 0)
            self.assertNotIn("discarded-text", json.dumps(result))
            first, again = (v["job_peak_commit_bytes"] for v in result["visits"])
            self.assertGreater(first, 0)
            self.assertGreaterEqual(again, first)
            for stage in [*result["visits"], result["tail"]]:
                self.assertTrue(stage["available"])
                self.assertGreaterEqual(stage["cpu_ms"], 0)
                self.assertGreaterEqual(stage["host_cpu_ms"], 0)
                self.assertAlmostEqual(stage["host_cpu_ms"], stage["host_user_ms"] + stage["host_kernel_ms"])
                self.assertGreater(stage["samples"], 0)
                self.assertGreater(stage["peak_private_bytes"], 0)


if __name__ == "__main__":
    unittest.main()
