"""合成数据回归，不启动浏览器、编译器或网络。"""

import json
import subprocess
import unittest
from pathlib import Path
from tempfile import TemporaryDirectory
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
        errors=[], reduced_motion=False,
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
                                   no_build=False, extended=True)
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

    def test_partial_failure_saves_evidence_and_no_label_reuse(self):
        with TemporaryDirectory() as directory:
            root = Path(directory)
            args = SimpleNamespace(label="sample", data_dir=root, target_dir=root,
                                   reduce_motion=False, offline=False, rounds=1,
                                   baseline=None, no_build=True, extended=False)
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
