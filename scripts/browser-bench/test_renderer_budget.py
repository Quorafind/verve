"""只用合成计数测试离线资源核对规则。"""

from contextlib import redirect_stdout
from copy import deepcopy
from io import StringIO
from pathlib import Path
from tempfile import TemporaryDirectory
import json
import sys
import unittest
from unittest.mock import patch

import renderer_budget as budget


def check_result():
    visit = dict(cpu_ms=20, user_ms=14, kernel_ms=6, peak_private_bytes=1024, peak_private_working_set_bytes=512,
                 job_peak_commit_bytes=2048, available=True, samples=50, cpu_samples=50, max_interval_ms=42)
    row = dict(cpu_ms=50, user_ms=35, kernel_ms=15, peak_commit_bytes=8192,
               timings=[dict(load_ms=100, settle_ms=3600, elapsed_ms=3700, **{"pass": i})
                        for i in (1, 2)],
               samples=dict(visits=[{**visit, "pass": i} for i in (1, 2)],
                            tail=dict(cpu_ms=10, user_ms=7, kernel_ms=3, available=True)),
               screenshot_sha256="image", checksum=123)
    return dict(status="complete", screenshot_sha256="image", checksum=123, runs=[
        dict(baseline=dict(deepcopy(row), process_count=1),
             isolated=dict(deepcopy(row), process_count=3)) for _ in range(3)
    ])


def window_result(desktop, tabs=4):
    row = dict(job=dict(cpu_ms=50, user_ms=35, kernel_ms=15, active=0, peak_commit_bytes=8192),
               idle=dict(cpu_ms=1, user_ms=0.7, kernel_ms=0.3, cumulative_cpu_ms=10,
                         private_bytes=10, private_working_set_bytes=9,
                         paged_pool_bytes=5, nonpaged_pool_bytes=3))
    data = dict(status="complete", runs={})
    startup = dict(cpu_ms=10, user_ms=7, kernel_ms=3, peak_commit_bytes=4096)
    if desktop:
        data.update(normal_close=True, long_idle=True)
        frame = dict(viewport=[800, 600], scale=1)
        row.update(documents=[dict(observations=[deepcopy(frame), deepcopy(frame)]) for _ in range(tabs)],
                   close_method="cli_close" if tabs > 1 else "quit_only",
                   retired_pages=dict(idle_start=[], idle_end=[]), idle_job=dict(job=startup, cpu_ms=1),
                   settle=dict(job={}, cpu_ms=9 - tabs), interaction=dict(job={}, cpu_ms=10),
                   after_interaction=row["idle"], exit_validation=dict(job={}, cpu_ms=1),
                   exit=dict(job=row["job"], cpu_ms=29))
        for i in range(1, tabs + 1):
            row[f"page_{i}"] = dict(job=dict(peak_commit_bytes=i * 512), cpu_ms=1)
        if tabs > 1:
            row["retired_pages"].update(after_close=[], survivor=[], reclaimed=[])
            row.update(close_validation=dict(job={}, cpu_ms=1), close_page=dict(job={}, cpu_ms=5),
                       survivor=dict(job={}, cpu_ms=4), after_close=row["idle"], reclaimed=row["idle"],
                       reclaim_validation=dict(job={}, cpu_ms=1), reclaim_job=dict(job={}, cpu_ms=1))
            row["exit"]["cpu_ms"] -= 12
        for phase in row.values():
            if isinstance(phase, dict) and "job" in phase:
                phase.update(user_ms=phase["cpu_ms"] * 0.7, kernel_ms=phase["cpu_ms"] * 0.3)
    else:
        row["idle"]["job_end"] = startup
        row.update(live_documents=[[tabs, 1]], pixels=[[25, 120, 89]],
                   animation=dict(signal="done-120-544px", cpu_ms=20, user_ms=14, kernel_ms=6,
                                  gap_cpu_ms=2, cumulative_cpu_ms=32,
                                  samples=100, max_sample_interval_ms=36,
                                  job_start=dict(peak_commit_bytes=5000), job_end=dict(peak_commit_bytes=6000),
                                  peak=dict(private_bytes=50, private_working_set_bytes=30)))
    pairs = data["runs"][str(tabs)] = []
    for _ in range(3):
        pair = dict(baseline=deepcopy(row), isolated=deepcopy(row))
        pair["baseline"]["job"]["process_count"] = 1
        pair["isolated"]["job"]["process_count"] = 1 + tabs
        pairs.append(pair)
    return data


def github_results():
    from test_github_home import example

    pairs = check_result()["runs"]
    result = []
    for mode in ("baseline", "isolated"):
        data = example(mode)
        visits = data["live"][0]["visits"]
        data.update(renderer_process=mode == "isolated", process_stats=True, process_samples=True,
                    rounds=len(pairs), live=[{"round": i, "visits": deepcopy(visits),
                                              "process_stats": pair[mode]}
                                             for i, pair in enumerate(pairs, 1)])
        result.append(data)
    return result


class GitHubBudgetTests(unittest.TestCase):
    def test_two_isolated_builds_require_matching_job_counts(self):
        before, after = github_results()
        before["renderer_process"] = True
        with self.assertRaisesRegex(ValueError, "进程数"):
            budget.github_report(before, after)
        for row in before["live"]:
            row["process_stats"]["process_count"] = 3
        code, text = budget.github_report(before, after, show_all=True)
        self.assertEqual(code, 0)
        self.assertIn("隔离基线", text)
        del before["renderer_process"]
        with self.assertRaises(ValueError):
            budget.github_report(before, after)

    def test_isolated_baseline_for_fixed_visits_and_rune(self):
        for data in (check_result(), window_result(False)):
            data["baseline_renderer_process"] = True
            with self.assertRaisesRegex(ValueError, "进程数"):
                budget.report("test", data)
            window = isinstance(data["runs"], dict)
            for pair in data["runs"]["4"] if window else data["runs"]:
                job = pair["baseline"]["job"] if window else pair["baseline"]
                job["process_count"] = 5 if window else 3
            self.assertIn("隔离基线", budget.report("test", data, show_all=True)[1])
            data["baseline_renderer_process"] = 1
            with self.assertRaises(ValueError):
                budget.report("test", data)

    def test_online_visits_use_their_own_cpu_and_peak_boundaries(self):
        before, after = github_results()
        for run in after["live"]:
            data = run["process_stats"]
            visits = data["samples"]["visits"]
            visits[1]["job_peak_commit_bytes"] += 1
            for key in ("cpu_ms", "kernel_ms"):
                visits[0][key] -= 1
                visits[1][key] += 1
        code, text = budget.github_report(before, after, show_all=True)
        self.assertEqual(code, 1)
        self.assertIn("复访末 Job 累计提交峰值", text)
        self.assertIn("复访内核态 CPU | 6.0000 | 7.0000 | +1 | 3/3", text)
        self.assertIn("全程 CPU | 50.0000 | 50.0000", text)

    def test_invalid_github_record_never_becomes_a_pair(self):
        for key, value in (("platform", ["other"]), ("renderer_process", False),
                           ("fixture_sha256", "other"), ("reduced_motion", True),
                           ("target", "other"), ("process_samples", False), ("rounds", 1)):
            before, after = github_results()
            after[key] = value
            with self.subTest(key=key), self.assertRaises(ValueError):
                budget.github_report(before, after)
        for key, value in (("cpu_ms", 49), ("process_count", 2)):
            before, after = github_results()
            after["live"][0]["process_stats"][key] = value
            with self.subTest(key=key), self.assertRaises(ValueError):
                budget.github_report(before, after)

    def test_github_cli_rejects_blind_interval_without_zeroing_peak(self):
        with TemporaryDirectory() as folder, patch.object(budget, "GITHUB_RUNS", Path(folder)):
            before, after = github_results()
            after["live"][0]["process_stats"]["samples"]["visits"][0]["max_interval_ms"] = 151
            for data in (before, after):
                path = Path(folder) / data["label"]
                path.mkdir()
                (path / "summary.json").write_text(json.dumps(data), encoding="utf8")
            argv = ["budget", "--all", "--github-pair", "baseline", "isolated"]
            with patch.object(sys, "argv", argv), redirect_stdout(StringIO()) as output:
                self.assertEqual(budget.main(), 2)
            self.assertIn("首访提交采样峰值 | – | – | 不可比", output.getvalue())
            self.assertIn("首访末 Job 累计提交峰值 | 0.0020", output.getvalue())


class BudgetTests(unittest.TestCase):
    def test_each_difference_uses_a_pair_before_taking_the_median(self):
        values = [dict(baseline={"x": a}, isolated={"x": b})
                  for a, b in [(10, 12), (30, 31), (60, 10)]]
        metric = budget.metric(values, "CPU", "x")
        self.assertEqual((metric.baseline, metric.isolated), (30, 12))
        self.assertEqual(metric.delta, 1)
        self.assertEqual(metric.increases, 2)
        self.assertTrue(metric.increased)

    def test_full_run_improvement_does_not_hide_a_second_visit_regression(self):
        data = check_result()
        for pair in data["runs"]:
            pair["isolated"]["cpu_ms"] -= 2
            pair["isolated"]["user_ms"] -= 2
            pair["isolated"]["samples"]["tail"]["cpu_ms"] -= 2
            pair["isolated"]["samples"]["tail"]["user_ms"] -= 2
            pair["isolated"]["samples"]["visits"][1]["peak_private_bytes"] += 1
        status, summary = budget.report("replay", data)
        self.assertEqual(status, 1)
        self.assertIn("复访提交采样峰值", summary)
        self.assertNotIn("首访提交采样峰值", summary)
        self.assertNotIn("全程 CPU", summary)
        self.assertIn("3/3", summary)
        self.assertIn("全程 CPU", budget.report("replay", data, True)[1])

    def test_kernel_increase_cannot_hide_behind_lower_user_time(self):
        data = check_result()
        for pair in data["runs"]:
            row = pair["isolated"]
            row["samples"]["visits"][0].update(user_ms=12, kernel_ms=8)
            row["samples"]["visits"][1].update(user_ms=16, kernel_ms=4)
        status, text = budget.report("split", data)
        self.assertEqual(status, 1)
        self.assertIn("首访内核态 CPU", text)
        self.assertIn("复访用户态 CPU", text)
        self.assertNotIn("全程 CPU", text)
        data["runs"][0]["isolated"]["samples"]["tail"].update(user_ms=6, kernel_ms=4)
        with self.assertRaisesRegex(ValueError, "两访"):
            budget.report("bad", data)

    def test_invalid_or_missing_measurements_cannot_pass_as_zero(self):
        for bad in (None, -1, False, "0", float("nan"), float("inf")):
            data = check_result()
            data["runs"][1]["isolated"]["samples"]["visits"][0]["cpu_ms"] = bad
            self.assertEqual(budget.report("bad", data)[0], 2)

    def test_diagnostic_or_incomplete_pairs_and_image_drift_are_rejected(self):
        for change in (dict(status="incomplete"), dict(gpu_stats=True), dict(image_stats=True),
                       dict(normal_close=False), dict(screenshot_sha256="other"),
                       dict(runs=check_result()["runs"][:2])):
            data = check_result()
            data.update(change)
            with self.assertRaises(ValueError):
                budget.report("ineligible", data)

    def test_check_count_work_cpu_and_boundaries(self):
        for change in (lambda r: r.pop("process_count"), lambda r: r.update(process_count=1),
                       lambda r: r.pop("timings"), lambda r: r["timings"].reverse(),
                       lambda r: r["timings"][1].update(elapsed_ms=3699),
                       lambda r: r["timings"][0].update(load_ms=-1),
                       lambda r: r.update(checksum=456), lambda r: r.update(user_ms=36),
                       lambda r: r["samples"]["tail"].update(cpu_ms=9),
                       lambda r: r["samples"]["visits"].reverse(),
                       lambda r: r["samples"]["visits"][0].update(available=False)):
            data = check_result()
            change(data["runs"][0]["isolated"])
            with self.assertRaises(ValueError):
                budget.report("bad", data)

    def test_page_startup_peaks_survive_a_lower_total_peak(self):
        data = window_result(True)
        for pair in data["runs"]["4"]:
            pair["isolated"]["page_2"]["job"]["peak_commit_bytes"] += 64
            pair["isolated"]["job"]["peak_commit_bytes"] -= 64
        status, text = budget.report("window", data)
        self.assertEqual(status, 1)
        self.assertIn("第 2 页打开至点击末 Job 累计提交峰值", text)
        self.assertNotIn("全程提交峰值", text)
        pair["isolated"]["page_2"]["job"]["peak_commit_bytes"] = 128
        with self.assertRaisesRegex(ValueError, "累计峰值"):
            budget.report("window", data)

    def test_job_checkpoints_are_cumulative_and_independent_of_sample_gaps(self):
        data = check_result()
        for pair in data["runs"]:
            first, again = pair["isolated"]["samples"]["visits"]
            first.update(job_peak_commit_bytes=3072, memory_comparable=False)
            again.update(job_peak_commit_bytes=4096)
        status, text = budget.report("trace", data)
        self.assertEqual(status, 2)
        self.assertEqual(text.count("不可比"), 2)
        self.assertIn("首访末 Job 累计提交峰值", text)
        self.assertIn("复访末 Job 累计提交峰值", text)
        for bad in (1024, 8193):
            again["job_peak_commit_bytes"] = bad
            with self.assertRaisesRegex(ValueError, "累计峰值"):
                budget.report("trace", data)
        del again["job_peak_commit_bytes"]
        self.assertEqual(budget.report("trace", data)[1].count("不可比"), 3)

    def test_missing_memory_coverage_preserves_cpu_and_job_peak(self):
        for fields in (dict(samples=1), dict(samples=47), dict(memory_comparable=False),
                       dict(max_interval_ms=None)):
            data = check_result()
            data["runs"][1]["isolated"]["samples"]["visits"][0].update(fields)
            status, text = budget.report("trace", data)
            self.assertEqual(status, 2)
            self.assertEqual(text.count("不可比"), 2)
            self.assertIn("首访提交采样峰值", text)
            self.assertNotIn("首访 CPU", text)
            self.assertNotIn("全程提交峰值", text)
        self.assertTrue(budget.memory_covered(dict(samples=3, cpu_samples=4, max_interval_ms=50)))
        new = dict(samples=30, cpu_samples=33, memory_comparable=True, max_memory_interval_ms=100)
        self.assertTrue(budget.memory_covered(new))
        self.assertFalse(budget.memory_covered(dict(new, max_memory_interval_ms=121)))
        self.assertFalse(budget.memory_covered(dict(new, first_blind_ms=101)))
        self.assertFalse(budget.memory_covered(dict(new, skipped_samples=0)))

    def test_animation_peaks_cannot_hide_behind_a_higher_exit_peak(self):
        for desktop in (False, True):
            data = window_result(desktop)
            if desktop:
                data["scenario"] = "gallery"
                example = window_result(False)["runs"]["4"][0]["baseline"]["animation"]
                for pair in data["runs"]["4"]:
                    for row in pair.values():
                        row["animation"] = deepcopy(example)
            for pair in data["runs"]["4"]:
                animation = pair["isolated"]["animation"]
                animation["job_start"]["peak_commit_bytes"] += 1
                animation["job_end"]["peak_commit_bytes"] += 1
            status, text = budget.report("window", data)
            self.assertEqual(status, 1)
            self.assertIn("动画放行前 Job 累计提交峰值", text)
            self.assertIn("动画末 Job 累计提交峰值", text)
            self.assertNotIn("全程提交峰值", text)
            animation.pop("job_start")
            self.assertEqual(budget.report("missing", data)[0], 2)

    def test_animation_coverage_only_affects_sampled_peaks(self):
        for updates in (dict(samples=1), dict(max_sample_interval_ms=121), dict(samples=None)):
            data = window_result(False)
            data["runs"]["4"][0]["isolated"]["animation"].update(updates)
            status, text = budget.report("gap", data)
            self.assertEqual(status, 2)
            self.assertEqual(text.count("不可比"), 2)
            self.assertIn("动画提交采样峰值", text)
            self.assertNotIn("动画末 Job", text)
            self.assertNotIn("动画 CPU", text)
        data = window_result(False)
        data["runs"]["4"][0]["isolated"]["animation"]["job_end"]["peak_commit_bytes"] = 9999
        with self.assertRaisesRegex(ValueError, "峰值倒退"):
            budget.report("bad", data)

    def test_validation_cost_and_job_segments_cannot_cancel_against_exit(self):
        for stage in ("close_validation", "exit_validation", "reclaim_validation", "idle_job", "reclaim_job"):
            data = window_result(True)
            for pair in data["runs"]["4"]:
                row = pair["isolated"]
                for key in ("cpu_ms", "kernel_ms"):
                    row[stage][key] += 1
                    row["exit"][key] -= 1
            status, text = budget.report("window", data)
            self.assertEqual(status, 1, stage)
            self.assertIn("内核态 CPU", text)
            self.assertNotIn("全程 CPU", text)
            row.pop(stage)
            self.assertEqual(budget.report("missing", data)[0], 2, stage)

    def test_all_desktop_memory_snapshots_preserve_system_pool_growth(self):
        data = window_result(True)
        for pair in data["runs"]["4"]:
            for phase in ("after_interaction", "after_close", "reclaimed"):
                pair["isolated"][phase] = dict(pair["isolated"][phase], nonpaged_pool_bytes=4)
        code, text = budget.report("pages", data)
        self.assertEqual(code, 1)
        for label in ("交互后", "关页后", "延迟回收后"):
            self.assertIn(label + "非分页池", text)
        self.assertNotIn("静置非分页池", text)

    def test_image_diagnostics_use_the_union_and_never_add_mapped_bytes(self):
        data = window_result(False)
        data["image_stats"] = True
        for pair in data["runs"]["4"]:
            for mode, row in pair.items():
                row["idle"]["images"] = dict(
                    exe=dict(union_bytes=20), dll=dict(union_bytes=40),
                    total=dict(union_bytes=60, shared_bytes=0,
                               mapped_bytes=200 if mode == "isolated" else 60))
        self.assertEqual(budget.report("images", data, diagnostics=True)[0], 0)
        for pair in data["runs"]["4"]:
            pair["isolated"]["idle"]["images"]["total"]["union_bytes"] = 70
            pair["isolated"]["idle"]["images"]["dll"]["union_bytes"] = 50
        code, text = budget.report("images", data, diagnostics=True)
        self.assertEqual(code, 1)
        self.assertIn("映像合计去重驻留", text)
        self.assertNotIn("CPU", text)
        del data["runs"]["4"][0]["baseline"]["idle"]["images"]["total"]
        self.assertEqual(budget.report("images", data, diagnostics=True)[0], 2)
        with self.assertRaises(ValueError):
            budget.report("regular", window_result(False), diagnostics=True)

    def test_gpu_diagnostics_compare_the_host_and_check_the_process_set(self):
        data = window_result(True, 2)
        data["gpu_stats"] = True
        for pair in data["runs"]["2"]:
            for mode, row in pair.items():
                row["parent_pid"] = 11
                for stage in ("idle_gpu", "interaction_gpu"):
                    row[stage] = dict(cpu_ms=1, user_ms=1, kernel_ms=0, job={})
                row["exit"]["cpu_ms"] -= 2
                row["exit"]["user_ms"] -= 2
                for key in ("idle", "after_interaction", "after_close"):
                    usage = dict(dedicated_bytes=12, shared_bytes=4, total_committed_bytes=17)
                    members = {"11": usage}
                    if mode == "isolated":
                        members["12"] = dict(usage, dedicated_bytes=99)
                        if key != "after_close":
                            members["13"] = None
                    row[key] = dict(row[key], processes=dict.fromkeys(members),
                                    gpu=dict(host=usage, processes=members))
        code, text = budget.report("gpu", data, show_all=True, diagnostics=True)
        self.assertEqual(code, 0)
        self.assertIn("交互后宿主 GPU 共享", text)
        self.assertIn("关页后宿主 GPU 总提交", text)
        self.assertNotIn("CPU", text)
        sample = data["runs"]["2"][0]["isolated"]["after_close"]["gpu"]
        sample["host"] = sample["processes"]["12"]
        with self.assertRaisesRegex(ValueError, "GPU"):
            budget.report("wrong-parent", data, diagnostics=True)
        sample["host"] = sample["processes"]["11"]
        del sample["processes"]["12"]
        with self.assertRaisesRegex(ValueError, "GPU"):
            budget.report("wrong-members", data, diagnostics=True)

    def test_only_measure_applicable_window_phases(self):
        desktop = dict(normal_close=True, scenario="button", long_idle=True)
        single = dict(budget.measurements(desktop, "1"))
        self.assertIn("退出前校验 CPU", single)
        self.assertNotIn("关页前校验 CPU", single)
        self.assertNotIn("延迟回收前校验 CPU", single)
        self.assertNotIn("动画末 Job 累计提交峰值", single)
        short = dict(budget.measurements(dict(desktop, long_idle=False), "4"))
        self.assertIn("关页前校验 CPU", short)
        self.assertNotIn("延迟回收前校验 CPU", short)
        self.assertNotIn("退出前校验 CPU", dict(budget.measurements({}, "4")))
        data = window_result(True)
        data["runs"]["4"][1]["isolated"]["animation"] = {}
        with self.assertRaisesRegex(ValueError, "按钮"):
            budget.report("bad", data)

    def test_live_sets_and_retired_processes_must_be_verified(self):
        for desktop, field in ((False, "live_documents"), (True, "retired_pages")):
            data = window_result(desktop)
            self.assertEqual(budget.report("window", data)[0], 0)
            if desktop:
                self.assertIn("延迟回收后", budget.report("window", data, True)[1])
            row = data["runs"]["4"][2]["isolated"]
            original = row[field]
            row[field] = [3]
            with self.assertRaisesRegex(ValueError, "存活文档"):
                budget.report("window", data)
            row[field] = original
            row["job"]["active"] = 1
            with self.assertRaisesRegex(ValueError, "未退出"):
                budget.report("window", data)

    def test_lifecycle_and_rune_geometry_reject_unequal_work(self):
        desktop = window_result(True)
        for pair in desktop["runs"]["4"]:
            for row in pair.values():
                row["page_states"] = {k: ["frozen"] * (3 if k.startswith("idle_") else 2) + ["live"]
                                      for k in row["retired_pages"]}
        self.assertEqual(budget.report("window", desktop)[0], 0)
        desktop["runs"]["4"][1]["isolated"]["page_states"]["idle_start"][1] = "live"
        with self.assertRaisesRegex(ValueError, "冻结"):
            budget.report("window", desktop)
        rune = window_result(False)
        for pair in rune["runs"]["4"]:
            for row in pair.values():
                row["viewport_rect"] = [253, 37, 938, 754]
            pair["isolated"]["viewport_diff"] = dict(pixels=938 * 754, above_three=0, max_channel_delta=3)
        self.assertEqual(budget.report("window", rune)[0], 0)
        diff = rune["runs"]["4"][1]["isolated"]["viewport_diff"]
        diff["max_channel_delta"] = 4
        with self.assertRaisesRegex(ValueError, "像素"):
            budget.report("window", rune)
        diff["max_channel_delta"] = 3
        rune["runs"]["4"][2]["isolated"]["viewport_rect"][2] = 950
        with self.assertRaisesRegex(ValueError, "视口"):
            budget.report("window", rune)

    def test_desktop_checks_method_geometry_and_job_deltas(self):
        for change in (lambda r: r.update(close_method="terminate_renderer"),
                       lambda r: r["documents"][0].pop("observations"),
                       lambda r: r["documents"][0]["observations"][1].update(scale=2),
                       lambda r: r["job"].update(process_count=4),
                       lambda r: r["exit"].update(cpu_ms=25)):
            data = window_result(True)
            change(data["runs"]["4"][1]["isolated"])
            with self.assertRaises(ValueError):
                budget.report("bad", data)
        data = window_result(True, 1)
        data["normal_close"] = False  # 单页两版都是 quit_only。
        self.assertEqual(budget.report("single", data)[0], 0)

    def test_gap_and_animation_total_must_balance_even_when_exit_gets_cheaper(self):
        data = window_result(False)
        for pair in data["runs"]["4"]:
            pair["isolated"]["animation"].update(gap_cpu_ms=3, cumulative_cpu_ms=33)
        status, text = budget.report("window", data)
        self.assertEqual(status, 1)
        self.assertIn("静置末至动画开始 CPU", text)
        self.assertIn("动画末累计 CPU", text)
        data["runs"]["4"][0]["isolated"]["animation"]["gap_cpu_ms"] = 2
        with self.assertRaisesRegex(ValueError, "动画末"):
            budget.report("bad", data)

    def test_desktop_startup_charges_each_tab_separately(self):
        stages = dict(budget.measurements({"normal_close": True}, "4"))
        self.assertEqual(stages["第 1 页打开至点击 CPU"], "page_1.cpu_ms")
        self.assertEqual(stages["第 4 页打开至点击 CPU"], "page_4.cpu_ms")
        self.assertEqual(stages["等待静置 CPU"], "settle.cpu_ms")
        self.assertNotIn("第 2 页打开至点击 CPU", dict(budget.measurements({}, "4")))

    def test_one_positive_resource_blocks_strict_mode(self):
        with TemporaryDirectory() as folder, patch.object(budget, "TARGET", Path(folder)):
            path = Path(folder) / "local"
            path.mkdir()
            data = check_result()
            for pair in data["runs"]:
                pair["isolated"]["cpu_ms"] += 1
                pair["isolated"]["user_ms"] += 1
                pair["isolated"]["samples"]["tail"]["cpu_ms"] += 1
                pair["isolated"]["samples"]["tail"]["user_ms"] += 1
            (path / "summary.json").write_text(json.dumps(data), encoding="utf8")
            for args, code in [([], 0), (["--check"], 1)]:
                with patch.object(sys, "argv", ["budget", "local", *args]), redirect_stdout(StringIO()):
                    self.assertEqual(budget.main(), code)


if __name__ == "__main__":
    unittest.main()
