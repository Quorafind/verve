"""合成数据回归，不启动浏览器、编译器或网络。"""

import json
import os
import subprocess
import sys
import unittest
from pathlib import Path
from tempfile import TemporaryDirectory
from time import monotonic, sleep
from types import SimpleNamespace
from unittest.mock import patch

import github_home as runner
from github_metrics import POSITIONS, RESIZE, SWEEP_STEPS
from github_report import SCENES, baseline_for, make_report, usable


def example(name="baseline", value=12):
    row = dict(commit_ms=value, first_text_list_ms=value, load_ms=value, first_large_text_list_ms=value,
               micro_ms=value, style_ms=value, layout_ms=value, css_unique=21, script_unique=55,
               style_visited=1000, style_restyled=600, layout_nodes=1200, layout_full=4,
               display_revisions=10, paint_items=100, settle_ms=6500, elapsed_ms=value + 6500)
    return dict(
        schema=1, label=name, utc="UTC", platform=["Windows", "AMD64"], status="complete",
        rounds=1, live=[{"round": 1, "visits": [dict(row, **{"pass": n}) for n in (1, 2)]}],
        engine={k: dict(total=[value, value + 2], style=[2, 3], layout=[1, 2],
                        event=[0, 1], list=[0, 1], full=0)
                for k in SCENES},
        verified={"resize": 7, "mutate": 6}, fixture_sha256="abc", target="p #2",
        errors=[], reduced_motion=False, renderer_process=True,
    )


class ReportTests(unittest.TestCase):
    def test_missing_heading_is_not_a_zero_or_a_faster_median(self):
        before, now = example(), example("now", 8)
        now["rounds"] = 2
        extra = example("extra", 30)["live"][0]
        extra["round"] = 2
        now["live"].append(extra)
        now["live"][0]["visits"][0]["first_large_text_list_ms"] = None
        self.assertTrue(usable(now))
        report = make_report(now, before)
        self.assertIn("| 首次 | 大字出现 | —、30.00 | — | 12.00 | — |", report)
        self.assertIn("8.00、30.00 | 19.00 | 12.00 | +7.00", report)
        self.assertIn("样本数量不同", report)
        self.assertIn("live-02.png", report)
        self.assertIn("| 重复 | 1000 | 600 | 1200 | 4 | 10 | 100 |", report)

    def test_changed_inputs_and_platform_suppress_deltas(self):
        before, now = example(), example("now", 8)
        self.assertIn("-33.3%", make_report(now, before))
        now["fixture_sha256"] = "def"
        now["reduced_motion"] = True
        report = make_report(now, before)
        self.assertIn("固定样本不同", report)
        self.assertIn("基线动效条件不同", report)
        self.assertNotIn("-33.3%", report)
        now["platform"] = ["Linux", "x86_64"]
        self.assertIn("平台或架构不同", make_report(now, before))

    def test_target_change_invalidates_only_mutations(self):
        before, now = example(), example("now", 8)
        now["target"] = "button #1"
        report = make_report(now, before)
        self.assertIn("变更目标不同", report)
        rows = report.splitlines()
        self.assertIn("-33.3%", next(r for r in rows if r.startswith("| 宽高同变 |")))
        self.assertNotIn("-33.3%", next(r for r in rows if r.startswith("| 仅改外观 |")))

    def test_automatic_online_baseline_requires_matching_process_mode(self):
        with TemporaryDirectory() as directory:
            root = Path(directory)
            for label, mode in [("old", None), ("local", False), ("isolated", True)]:
                folder = root / label
                folder.mkdir()
                data = example(label)
                if mode is None:
                    del data["renderer_process"]
                else:
                    data["renderer_process"] = mode
                (folder / "summary.json").write_text(json.dumps(data), encoding="utf-8")
                if mode is None:
                    self.assertIsNone(baseline_for(root / "new", None))
                    self.assertEqual(baseline_for(root / "new", None, offline=True)["label"], label)
            self.assertEqual(baseline_for(root / "new", None)["label"], "isolated")
            self.assertEqual(baseline_for(root / "new", None, renderer_process=False)["label"], "local")
            old = baseline_for(root / "new", "old")
            self.assertIn("未记录进程模式", make_report(example(), old))
            selected = baseline_for(root / "new", "local")
            report = make_report(dict(example(), rebuilt=False, process_stats=False), selected)
            self.assertIn("独立渲染进程", report)
            self.assertIn("未核验进程数", report)
            self.assertIn("`local`（单进程）", report)

    def test_default_renderer_and_explicit_single_process_build(self):
        with TemporaryDirectory() as directory:
            for flags, isolated in [([], True), (["--renderer-process"], True), (["--single-process"], False)]:
                with self.subTest(flags=flags), patch.object(sys, "argv", ["github_home.py", *flags]):
                    self.assertIs(runner.options().renderer_process, isolated)
            with (patch.object(sys, "argv", ["github_home.py", "--single-process", "--renderer-process"]),
                  patch.object(sys, "stderr"), self.assertRaises(SystemExit)):
                runner.options()
            with patch.object(sys, "argv", ["github_home.py", "--single-process", "--offline",
                                            "--label", "local", "--data-dir", directory]):
                args = runner.options()
            with (patch.object(runner, "fingerprint", return_value={}),
                  patch.object(runner, "measure_engine"), patch("builtins.print"),
                  patch.object(runner, "execute") as execute):
                self.assertEqual(runner.run(args), 0)
            command = execute.call_args.args[2]
            self.assertIn("--no-default-features", command)
            enabled = {item for i, arg in enumerate(command) if arg == "--features"
                       for item in command[i + 1].split(",")}
            self.assertEqual(enabled, {"verve-browser/jit", "verve-browser/gpui", "verve-browser/web",
                                       "verve-browser/gpu-video", "verve-browser/devtools",
                                       "verve-layout/default"})

    def test_incomplete_or_corrupt_runs_never_replace_baseline(self):
        with TemporaryDirectory() as directory:
            root = Path(directory)
            for name, status in [("good", "complete"), ("failed", "incomplete")]:
                run = root / name
                run.mkdir()
                sample = example(name)
                sample["status"] = status
                (run / "summary.json").write_text(json.dumps(sample), encoding="utf-8")
            (root / "broken").mkdir()
            (root / "broken/summary.json").write_text("{", encoding="utf-8")
            self.assertEqual(baseline_for(root / "new", None)["label"], "good")
            self.assertIsNone(baseline_for(root / "new", None, reduced=True))
            with self.assertRaises(ValueError):
                baseline_for(root / "new", "failed")
            bad = example()
            bad["engine"]["paint"]["total"] = [3, 2]
            self.assertFalse(usable(bad))

    def test_truncated_or_duplicated_samples_are_never_a_baseline(self):
        bad = example()
        bad["live"][0]["visits"][1]["elapsed_ms"] -= 1
        self.assertFalse(usable(bad))
        bad = example()
        bad["live"] *= 2
        bad["rounds"] = 2
        self.assertFalse(usable(bad))
        for field in ("style", "layout", "full", "event", "list"):
            bad = example()
            del bad["engine"]["both"][field]
            self.assertFalse(usable(bad))


    def test_resize_layout_work_and_legacy_baseline(self):
        before, now = example(), example("now", 8)
        for key in RESIZE:
            now["engine"][key].update(layout_full=2, relayout_nodes=[3, 20])
        self.assertTrue(usable(before))
        self.assertTrue(usable(now))
        report = make_report(now, before)
        self.assertIn("| 改宽 | 2 | — | 3 / 20 | — |", report)
        self.assertIn("-33.3%", next(r for r in report.splitlines() if r.startswith("| 改宽 |")))
        for key in RESIZE:
            before["engine"][key].update(layout_full=0, relayout_nodes=[0, 0])
        self.assertIn("| 改宽 | 2 | 0 | 3 / 20 | 0 / 0 |", make_report(now, before))
        now["engine"]["width"]["relayout_nodes"] = [20, 3]
        self.assertFalse(usable(now))
        del now["engine"]["width"]["relayout_nodes"]
        self.assertFalse(usable(now))
        del now["engine"]["width"]["layout_full"]
        self.assertFalse(usable(now))

    def test_extended_results_distinguish_relayout_from_recascade(self):
        data = example()
        data["extended"] = True
        self.assertFalse(usable(data))
        data["positions"] = {
            key: dict(total=[0.1, 0.2], layout=[0.01, 0.03], full=0, relayout_nodes=[0, 0])
            for key in POSITIONS
        }
        data["sweep"] = [
            dict(leg=leg, start=a, end=b, full=False, layout_full=True, elements=212,
                 relayout_nodes=2106, event=1, style=2, layout=3, list=4, total=10)
            for leg, a, b in SWEEP_STEPS
        ]
        report = make_report(data, None)
        self.assertIn("28 步全量对照", report)
        self.assertIn("首次 | 740x660 → 975x660", report)
        self.assertIn("212 | 否 | 是 | 2106", report)
        self.assertIn("`svg.y` | 0.010 / 0.030 | 0.100 / 0.200 | 0 / 0 | 0 / 32", report)
        self.assertTrue(usable(data))
        data["sweep"].pop()
        self.assertFalse(usable(data))


class RunnerTests(unittest.TestCase):
    def test_independent_job_and_host_clocks(self):
        for count, delta, expected in [(1, -156250, 0), (1, 156250, 0), (3, -156250, None)]:
            with self.subTest(count=count, delta=delta):
                usage = runner.JobAccounting(user=200000000, kernel=8437500, total=count)
                row = runner.cpu_accounting(usage, 208437500 - delta)
                self.assertEqual(row["cpu_ms"], 20843.75)
                self.assertEqual(row["job_minus_host_ms"], delta / 10000)
                self.assertEqual(row["children_cpu_ms"], expected)
                row.update(process_count=count, wall_ms=21270.5, peak_commit_bytes=594 * 2**20)
                report = runner.process_report(dict(renderer_process=count > 1, rebuilt=True,
                                                    live=[dict(round=1, process_stats=row)]))
                self.assertIn(f"{delta / 10000:+.4f} ms", report)
                self.assertIn("| 0.00 | 594.00 |" if count == 1 else "| 不可估 | 594.00 |", report)

    @unittest.skipUnless(sys.platform == "win32" and sys.getwindowsversion().major >= 10,
                         "需要 Windows 10+ Job Object")
    def test_job_includes_already_exited_children_and_only_this_run(self):
        # 两个子进程先后退出且内存不重叠，不能只看采样时刻仍活着的 PID。
        child = ("import time; data=bytearray(16*1024*1024); end=time.process_time()+0.08\n"
                 "while time.process_time()<end: pass")
        parent = ("import subprocess, sys, os\n"
                  "print(os.getpid())\n"
                  "print('诊断'.encode().hex(), file=sys.stderr)\n"
                  "for _ in range(2):\n"
                  f" subprocess.run([sys.executable, '-B', '-S', '-c', {child!r}],"
                  " creationflags=subprocess.DETACHED_PROCESS, check=True)")
        # 浏览器是 GUI 子系统。普通 python.exe 在 CREATE_NO_WINDOW 下仍可能
        # 携带 conhost.exe，使精确的父子数断言失效。
        with (TemporaryDirectory() as directory, patch("builtins.print"),
              patch.object(runner, "WINDOW_FLAGS", subprocess.DETACHED_PROCESS)):
            root = Path(directory)
            cmd = [sys.executable, "-B", "-S", "-c"]
            stats = {}
            output, error = runner.execute(root, "nested", cmd + [parent], process_stats=stats)
            self.assertEqual(int(output), stats["host_pid"])
            self.assertEqual(error.strip(), "诊断".encode().hex())
            self.assertEqual(stats["process_count"], 3)
            self.assertGreater(stats["job_faults"], 0)
            self.assertGreaterEqual(stats["children_cpu_ms"], 120)
            self.assertAlmostEqual(stats["cpu_ms"], stats["host_cpu_ms"] + stats["children_cpu_ms"])
            self.assertAlmostEqual(stats["cpu_ms"], stats["kernel_ms"] + stats["user_ms"])
            self.assertGreaterEqual(stats["peak_process_commit_bytes"], 16 * 1024**2)
            self.assertGreaterEqual(stats["peak_commit_bytes"], stats["peak_process_commit_bytes"])
            self.assertEqual(json.loads((root / "nested.process.json").read_text()), stats)
            solo = {}
            runner.execute(root, "solo", cmd + ["pass"], process_stats=solo)
            self.assertEqual(solo["process_count"], 1)
            self.assertEqual(solo["children_cpu_ms"], 0)

    @unittest.skipUnless(sys.platform == "win32" and sys.getwindowsversion().major >= 10,
                         "需要 Windows 10+ Job Object")
    def test_timeout_only_detaches_accounting(self):
        # 观测器先超时，随后才给合成进程写入许可。进程须能独立完成并正常退出。
        script = ("import sys\nfrom pathlib import Path\nfrom time import monotonic, sleep\n"
                  "root = Path(sys.argv[1])\n"
                  "end = monotonic() + 4\n"
                  "while monotonic() < end:\n"
                  " if (root / 'release').exists():\n"
                  "  (root / 'done').touch()\n"
                  "  break\n"
                  " sleep(.01)")
        with TemporaryDirectory() as directory, open(os.devnull, "wb") as devnull:
            root = Path(directory)
            cmd = [sys.executable, "-B", "-S", "-c", script, directory]
            with self.assertRaises(subprocess.TimeoutExpired):
                runner.WindowsJob().run(Path.cwd(), cmd, devnull, devnull, {}, timeout=0)
            (root / "release").touch()
            deadline = monotonic() + 5
            while monotonic() < deadline and not (root / "done").exists():
                sleep(0.01)
            self.assertTrue((root / "done").exists())

    @unittest.skipUnless(sys.platform == "win32" and sys.getwindowsversion().major >= 10,
                         "需要 Windows 10+ Job Object")
    def test_sampled_tail_includes_child_after_parent_exit(self):
        # 父进程结束后子进程才开始计算，确保终点取 Job 排空时刻。
        child = """
import time
time.sleep(.35)
until = time.process_time() + .12
while time.process_time() < until:
    pass
"""
        parent = f"""
import subprocess, sys, time
for n in (1, 2):
    time.sleep(.22)
    print('[check] pass=%d done' % n, file=sys.stderr, flush=True)
subprocess.Popen([sys.executable, '-I', '-B', '-c', {child!r}],
                 creationflags=subprocess.CREATE_NO_WINDOW,
                 stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
"""
        with TemporaryDirectory() as directory:
            stats = {}
            runner.execute(Path(directory), "sampled", [sys.executable, "-I", "-B", "-c", parent],
                           process_stats=stats, samples=True)
            trace = stats["samples"]
            self.assertLessEqual(0, stats["spawn_ms"])
            self.assertLessEqual(stats["spawn_ms"], stats["wall_ms"])
            self.assertLessEqual(stats["spawn_ms"], trace["visits"][0]["first_blind_ms"] + .001)
            self.assertGreaterEqual(trace["tail"]["active_at_exit"], 1)
            self.assertGreaterEqual(trace["tail"]["cpu_ms"], 100)
            parts = [*trace["visits"], trace["tail"]]
            for key in ("cpu_ms", "user_ms", "kernel_ms"):
                self.assertAlmostEqual(sum(row[key] for row in parts), stats[key])
            for part in parts:
                self.assertAlmostEqual(part["cpu_ms"], part["user_ms"] + part["kernel_ms"])

    def test_resource_segments_keep_unknown_fields_separate_from_zero(self):
        row = dict(cpu_ms=0.0, peak_private_bytes=3 * 2**20,
                   peak_private_working_set_bytes=None, samples=9, max_interval_ms=43)
        stats = dict(cpu_ms=64, host_cpu_ms=24, process_count=3,
                     peak_commit_bytes=8 * 2**20, wall_ms=2000,
                     samples=dict(visits=[row, dict(row, cpu_ms=4, user_ms=3, kernel_ms=1,
                                                   host_cpu_ms=1.75, host_kernel_ms=0.25,
                                                   memory_comparable=False, max_memory_interval_ms=146,
                                                   job_peak_commit_bytes=7 * 2**20)],
                                  tail=dict(row, cpu_ms=None)))
        report = runner.process_report(dict(renderer_process=True, rebuilt=True, process_samples=True,
                                            live=[dict(round=1, process_stats=stats)]))
        self.assertIn("| 1 | 首访 | 0.00 | 不可估 | 不可估 | 3.00 | 不可估 | 9 | 43.00 |", report)
        self.assertIn("| 1 | 复访 | 4.00 | 3.00 | 1.00 | 不可估 | 不可估 | 9 | 43.00 | 146.00 | 不可比 |", report)
        self.assertIn("| 1 | 截图及退出 | 不可估 |", report)
        self.assertIn("| 146.00 | 不可比 | 7.00 |", report)
        self.assertIn("| 7.00 | 缺失 | 1.75 | 0.25 |", report)
        self.assertIn("| 7.00 | 缺失 |", report)

    def test_build_flag_and_accounting_belong_to_each_pair_of_visits(self):
        with TemporaryDirectory() as directory:
            root = Path(directory)
            with patch.object(sys, "argv", ["github_home.py",
                                            "--data-dir", str(root), "--label", "pair",
                                            "--rounds", "1"]):
                args = runner.options()
            args.process_stats = True

            metrics = dict(cpu_ms=42, process_count=3, host_cpu_ms=12, children_cpu_ms=30,
                           peak_commit_bytes=64 * 2**20, wall_ms=123)

            def web(_folder, _browser, _reduced, index, stats, *, samples):
                self.assertFalse(samples)
                self.assertEqual(index, 1)
                stats.update(metrics)
                return example()["live"][0]["visits"]

            with (patch.object(runner, "fingerprint", return_value={}),
                  patch.object(runner, "measure_engine"), patch("builtins.print"),
                  patch.object(runner, "measure_web", side_effect=web),
                  patch.object(runner, "execute") as execute):
                self.assertEqual(runner.run(args), 0)
                args.label, args.no_build = "wrong-mode", True
                metrics["process_count"] = 1
                self.assertEqual(runner.run(args), 1)
                args.label, args.renderer_process = "wrong-baseline", False
                metrics["process_count"] = 3
                self.assertEqual(runner.run(args), 1)
                execute.assert_called_once()
            command = execute.call_args.args[2]
            self.assertIn("verve-browser/renderer-process", command)
            self.assertNotIn("--no-default-features", command)
            self.assertIn("verve-browser/jit", command)
            self.assertNotIn("verve-browser/renderer-process", runner.CARGO)
            result = json.loads((root / "runs/pair/summary.json").read_text(encoding="utf-8"))
            self.assertTrue(result["renderer_process"])
            self.assertTrue(result["process_stats"])
            self.assertEqual(result["live"][0]["process_stats"], dict(metrics, process_count=3))
            self.assertEqual(len(result["live"][0]["visits"]), 2)
            report = (root / "runs/pair/report.md").read_text(encoding="utf-8")
            self.assertIn("| 1 | 3 | 123.00 | 42.00 | 12.00 | 30.00 | 64.00 |", report)
            bad = json.loads((root / "runs/wrong-mode/summary.json").read_text(encoding="utf-8"))
            self.assertEqual(bad["status"], "incomplete")
            self.assertIn("独立渲染进程", bad["errors"][0])
            bad = json.loads((root / "runs/wrong-baseline/summary.json").read_text(encoding="utf-8"))
            self.assertEqual(bad["status"], "incomplete")
            self.assertIn("单进程基线", bad["errors"][0])

    def test_sampled_run_also_enables_final_accounting(self):
        with (patch.object(sys, "platform", "win32"),
              patch.object(sys, "getwindowsversion", create=True, return_value=SimpleNamespace(major=10)),
              patch.object(sys, "argv", ["github_home.py", "--process-samples"])):
            args = runner.options()
        self.assertTrue(args.process_stats)
        self.assertTrue(args.process_samples)

    def test_accounting_requires_a_supported_live_run(self):
        for flags in (["--process-stats", "--offline"], ["--process-stats"],
                      ["--process-samples"], ["--process-samples", "--offline"]):
            with (patch.object(sys, "platform", "linux"),
                  patch.object(sys, "argv", ["github_home.py", *flags]),
                  patch("sys.stderr"), self.assertRaises(SystemExit) as exit_code):
                runner.options()
            self.assertEqual(exit_code.exception.code, 2)

    def test_fixed_public_navigation_and_viewport(self):
        with TemporaryDirectory() as directory:
            root = Path(directory)
            png = root / "live-01.png"
            fake = example()["live"][0]["visits"]
            with (patch.object(runner, "execute", return_value=("", "")) as execute,
                  patch.object(runner, "parse_live", return_value=fake)):
                png.write_bytes(b"wrong viewport")
                with self.assertRaises(ValueError):
                    runner.measure_web(root, Path("verve"), False, 1)
                header = bytes.fromhex("89504e470d0a1a0a0000000d494844520000050000000320")
                png.write_bytes(header)
                with self.assertRaises(ValueError):
                    runner.measure_web(root, Path("verve"), False, 1)
                png.write_bytes(header + bytes.fromhex("0000000049454e44ae426082"))
                self.assertEqual(runner.measure_web(root, Path("verve"), False, 1), fake)
                command = execute.call_args.args[2]
                self.assertEqual(command[1:3], ["--check", "https://github.com/"])
                self.assertEqual(command[command.index("--viewport") + 1], "1280x800")
                self.assertIn("--repeat-once", command)
                self.assertIn("--timings", command)
                self.assertIn("--web-fonts", command)
                self.assertNotIn("--reduce-motion", command)
                self.assertNotIn("--data-dir", command)
                runner.measure_web(root, Path("verve"), True, 1)
                self.assertIn("--reduce-motion", execute.call_args.args[2])
                fake[0]["elapsed_ms"] -= 1
                with self.assertRaisesRegex(ValueError, "观察时间"):
                    runner.measure_web(root, Path("verve"), False, 1)

    def test_verify_and_target_must_be_complete(self):
        runner.check_full("class apply boxes=15 ok\nclass restore boxes=30 ok\n", 2)
        with self.assertRaises(ValueError):
            runner.check_full("class apply boxes=15 ok\n", 2)
        self.assertEqual(runner.mutation_target("mutation target section, div, main #10\n"),
                         "section, div, main #10")
        with self.assertRaises(ValueError):
            runner.mutation_target("unexpected\n")

    def test_offline_absence_never_requests_a_fixture(self):
        with TemporaryDirectory() as directory, patch.object(runner, "capture") as capture:
            args = SimpleNamespace(data_dir=Path(directory), fixture=None, offline=True)
            with self.assertRaises(ValueError):
                runner.fixture_for(args)
            capture.assert_not_called()

    def test_capture_once_and_reuse_bytes(self):
        with TemporaryDirectory() as directory, patch.object(runner, "capture") as capture:
            args = SimpleNamespace(data_dir=Path(directory), fixture=None, offline=False)
            capture.side_effect = lambda dest: dest.write_bytes(b"<p>fixture</p>")
            initial = runner.fixture_for(args)
            self.assertEqual(runner.fixture_for(args), initial)
            capture.assert_called_once_with(initial)
            self.assertEqual(initial.read_bytes(), b"<p>fixture</p>")

    def test_no_mutation_timing_without_verification(self):
        with TemporaryDirectory() as directory:
            root = Path(directory)
            file = root / "fragment"
            file.write_bytes(b"<article>test</article>")
            args = SimpleNamespace(fixture=file, extended=False)
            with patch.object(runner, "execute", return_value=("", "")) as task:
                with self.assertRaises(ValueError):
                    runner.measure_engine(root, args, Path("engine"), {})
            task.assert_called_once()

    def test_extended_mode_runs_position_check_before_timing(self):
        with TemporaryDirectory() as directory:
            root = Path(directory)
            args = SimpleNamespace(label="extended", data_dir=root, target_dir=root,
                                   reduce_motion=False, offline=True, rounds=1, baseline=None,
                                   no_build=False, extended=True, renderer_process=False,
                                   process_stats=False, process_samples=False)
            with (patch.object(runner, "fingerprint", return_value={}),
                  patch.object(runner, "measure_engine"), patch("builtins.print"),
                  patch.object(runner, "execute", return_value=("result", "")) as execute,
                  patch.object(runner, "parse_positions", return_value={}) as parse):
                self.assertEqual(runner.run(args), 0)
                self.assertEqual([c.args[1] for c in execute.call_args_list],
                                 ["build", "positions-verify", "positions"])
                self.assertIn("position_bench", execute.call_args_list[0].args[2])
                self.assertEqual(execute.call_args_list[1].args[2][-1], "--verify")
                parse.assert_called_once_with("result", "result")

    def test_renderer_count_must_match_the_two_navigations(self):
        for count in (2, 4):
            with self.subTest(count=count), TemporaryDirectory() as directory:
                root = Path(directory)
                args = SimpleNamespace(label="mismatch", data_dir=root, target_dir=root,
                                       reduce_motion=False, offline=False, rounds=1, baseline=None,
                                       no_build=True, extended=False, renderer_process=True,
                                       process_stats=True, process_samples=False)

                def measure(folder, browser, motion, index, stats, *, samples):
                    stats["process_count"] = count
                    return [{}, {}]

                with (patch.object(runner, "fingerprint", return_value={}),
                      patch.object(runner, "measure_web", side_effect=measure),
                      patch.object(runner, "measure_engine") as local, patch("builtins.print")):
                    self.assertEqual(runner.run(args), 1)
                    local.assert_called_once()
                result = json.loads((root / "runs/mismatch/summary.json").read_bytes())
                self.assertEqual(result["status"], "incomplete")
                self.assertEqual(result["live"], [])
                self.assertIn(f"预期 3 个进程，实际 {count} 个", result["errors"][0])

    def test_partial_failure_saves_evidence_and_no_label_reuse(self):
        with TemporaryDirectory() as directory:
            root = Path(directory)
            args = SimpleNamespace(label="sample", data_dir=root, target_dir=root,
                                   reduce_motion=False, offline=False, rounds=1,
                                   baseline=None, no_build=True, extended=False,
                                   renderer_process=False, process_stats=False, process_samples=False)
            with (patch.object(runner, "fingerprint", return_value={}),
                  patch.object(runner, "measure_web",
                               side_effect=subprocess.TimeoutExpired("test", 59)),
                  patch.object(runner, "measure_engine") as local, patch("builtins.print")):
                self.assertEqual(runner.run(args), 1)
                local.assert_called_once()
                with self.assertRaises(FileExistsError):
                    runner.run(args)
            path = root / "runs/sample"
            item = json.loads((path / "summary.json").read_text(encoding="utf-8"))
            self.assertEqual(item["status"], "incomplete")
            self.assertTrue(item["errors"])
            self.assertTrue((path / "report.md").is_file())


if __name__ == "__main__":
    unittest.main()
