import argparse
import json
import unittest
from unittest.mock import Mock, patch

import renderer_windows as windows


class WindowTests(unittest.TestCase):
    def test_graphical_single_process_requires_explicit_opt_in(self):
        parser = argparse.ArgumentParser()
        windows.graphical_baseline_option(parser)
        self.assertTrue(parser.parse_args([]).baseline_renderer_process)
        args = parser.parse_args(["--baseline-single-process"])
        self.assertFalse(args.baseline_renderer_process)
        self.assertTrue(args.graphical)
        self.assertFalse(args.gpu_memory)
        self.assertTrue(parser.parse_args(["--gpu-memory"]).gpu_memory)

    def test_gpu_diagnostic_is_optional_and_checks_members_after_query(self):
        job = Mock(pid=9)
        job.stats.return_value = {"active": 1}
        sample = {9: {"dedicated_bytes": None, "reason": "无目标 GPU 实例"}}
        with (patch.object(windows, "job_pids", return_value=[9]) as members,
              patch.object(windows, "memory", return_value=(90, 30)),
              patch.object(windows, "gpu_memory", return_value=sample) as read):
            self.assertNotIn("gpu", windows.snapshot(None, None, job, [9, 9]))
            read.assert_not_called()
            row = windows.snapshot(None, None, job, [9, 9], gpu=True)
            read.assert_called_once_with({9})
            self.assertEqual(row["gpu"], sample)
            self.assertEqual(row["working"], 30)
            members.side_effect = [[9], [9], [9, 8]]
            self.assertIsNone(windows.snapshot(None, None, job, [9, 9], gpu=True))

    def test_missing_resident_data_only_allowed_for_absent_renderers(self):
        row = dict(pids=[5, 5, 5], working=22, renderer_working=None)
        self.assertEqual(windows.sampled_pids("hidden", row), [5])
        with self.assertRaises(ValueError):
            windows.sampled_pids("hidden", {**row, "working": None})
        with self.assertRaises(ValueError):
            windows.sampled_pids("hidden", {**row, "pids": [5, 6, 7]})

    def test_snapshot_rechecks_job_members_and_active_count(self):
        job = Mock(pid=9)
        for after, active in [([9, 7], 2), ([9, 1, 7], 3), ([9, 1], 1)]:
            job.stats.return_value = {"active": active}
            with self.subTest(after=after, active=active), \
                    patch.object(windows, "job_pids", side_effect=[[9, 1], after]), \
                    patch.object(windows, "memory", return_value=(70, 40)):
                self.assertIsNone(windows.snapshot(None, None, job, [9, 1]))

    def test_document_order_is_independent_of_pid_sort_and_json_key_type(self):
        job = Mock(pid=9)
        job.stats.return_value = {"active": 3}
        with patch.object(windows, "job_pids", return_value=[9, 1, 7]), \
                patch.object(windows, "memory", side_effect=[(6, 5), (8, 7), (90, 30)]):
            row = windows.snapshot(None, None, job, [9, 7, 1])
        self.assertEqual(row["working"], 42)
        self.assertEqual(row["host_working"], 30)
        self.assertEqual(row["renderer_working"], 12)
        self.assertEqual(row["window_working"], {"1": 7, "2": 5})
        legacy = json.loads(json.dumps({k: row[k] for k in ("working", "pids", "members")}))
        self.assertEqual(windows.working_sets(legacy)["window_working"], row["window_working"])
        with self.assertRaises(ValueError):
            windows.working_sets(dict(legacy, working=41))
        legacy["members"]["5"] = [10, 5]
        with self.assertRaises(ValueError):
            windows.working_sets(legacy)

    def test_missing_document_reading_does_not_hide_other_measurements(self):
        job = Mock(pid=9)
        job.stats.return_value = {"active": 3}
        with patch.object(windows, "job_pids", return_value=[9, 1, 7]), \
                patch.object(windows, "memory", side_effect=[(6, None), (8, 7), (90, 30)]):
            row = windows.snapshot(None, None, job, [9, 7, 1])
        self.assertIsNone(row["working"])
        self.assertIsNone(row["renderer_working"])
        self.assertEqual(row["host_working"], 30)
        self.assertEqual(row["window_working"], {"1": 7, "2": None})

    def test_threaded_windows_do_not_charge_host_as_renderers(self):
        job = Mock(pid=9)
        job.stats.return_value = {"active": 1}
        with patch.object(windows, "job_pids", return_value=[9]), \
                patch.object(windows, "memory", return_value=(90, 30)) as read:
            row = windows.snapshot(None, None, job, [9, 9, 9])
        read.assert_called_once()
        self.assertEqual(row["working"], row["host_working"])
        self.assertIsNone(row["renderer_working"])
        self.assertEqual(row["window_working"], {})

    def test_per_added_is_calculated_before_aggregation_from_legacy_rows(self):
        def run(first, six):
            record = {"job": {"cpu_ms": 1, "peak_commit_bytes": 1}}
            for phase, count in windows.STAGES.items():
                host = (first if count == 1 else six) * 2**20
                ids = [10, *range(1, count + 1)]
                members = {str(pid): [0, 2**20] for pid in ids[1:]}
                members["10"] = [host, host]
                record[phase] = dict(pids=ids, members=members, working=host + count * 2**20)
            return record

        pairs = [dict(baseline=run(a, b), isolated=run(c, d))
                 for a, b, c, d in [(40, 30, 50, 30), (10, 30, 20, 30), (20, 25, 5, 15)]]
        report = windows.report(pairs)
        self.assertIn("每新增一窗 | 宿主私有工作集 MiB | 1.00 | 2.00 | -2.00 |", report)
        self.assertIn("每新增一窗 | 整树私有工作集 MiB | 2.00 | 3.00 | -2.00 |", report)
        self.assertIn("六窗 | 第 6 窗渲染进程私有工作集 MiB | 1.00 | 1.00 | 0.00 |", report)
        self.assertNotIn("per_added", pairs[0]["baseline"])

    def test_pid_markers_preserve_window_order(self):
        self.assertEqual(windows.MARK.findall(b"ignored\nVERVE_WINDOWS six_idle 9 1 2 3 4 5 6\r\n"),
                         [(b"six_idle", b"9 1 2 3 4 5 6")])
        self.assertFalse(windows.MARK.findall(b"VERVE_WINDOWS closed 9 1"))
        windows.check_stage("closed", [9, 1], 9, [9, 1, 2, 3, 4, 5, 6], True)
        windows.check_stage("two", [9, 9, 9], 9, [9, 9], False)

    def test_rejects_wrong_host_shared_document_or_replacement(self):
        for ids in ([8, 1, 2], [9, 1, 1], [9, 1, 9], [9, 1, 0], [9, 2, 3], [9, 1]):
            with self.subTest(pids=ids), self.assertRaises(ValueError):
                windows.check_stage("two", ids, 9, [9, 1], True)
        with self.assertRaises(ValueError):
            windows.check_stage("first", [9, 1], 9, [], False)

    def test_missing_working_set_is_not_zero_and_deltas_are_paired(self):
        pairs = []
        for a, b in [(100, 90), (30, 15), (10, 60)]:
            def row(value):
                data = {name: {"private": value * 2**20, "host": 2**20, "working": None}
                        for name in windows.STAGES}
                data["job"] = {"cpu_ms": 20, "peak_commit_bytes": 120 * 2**20}
                return data
            pairs.append({"baseline": row(a), "isolated": row(b)})
        text = windows.report(pairs)
        self.assertIn("六窗 | 整树专用提交 MiB | 30.00 | 60.00 | -10.00 |", text)
        self.assertIn("一窗静置 | 整树私有工作集 MiB | – | – | – |", text)


if __name__ == "__main__":
    unittest.main()
