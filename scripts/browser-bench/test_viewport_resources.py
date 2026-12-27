"""只用合成样本和模拟进程，不依赖 Windows 或浏览器。"""

import argparse
import json
from pathlib import Path
from tempfile import TemporaryDirectory
import unittest
from unittest.mock import patch

import viewport_resources as bench


def sample(n):
    return dict.fromkeys(bench.METRICS, n) | {"private_samples": 3, "final_peak_read": True}


class ResourceTests(unittest.TestCase):
    def test_complete_default_and_sweep(self):
        row = (" event 0/1 style 2/3 layout 3/4 list 1/2 total 6/9 ms (p50/p95)"
               " full=1/32 layout_full=32/32 relayout_nodes=15/56")
        default = "\n".join(key + row for key in bench.RESIZE)
        sweep = "\n".join(
            f"{leg} {a}->{b} CSS px  event 1 style 2 layout 3 list 4 total 10 ms "
            "full=true elements=24 layout_full=false relayout_nodes=10"
            for leg, a, b in bench.SWEEP_STEPS
        )
        bench.validate_output("default", default)
        bench.validate_output("default", default.replace(" layout_full=32/32 relayout_nodes=15/56", ""))
        bench.validate_output("sweep", sweep)
        for mode, bad in (("default", default.replace("1/32", "1/31")),
                          ("sweep", sweep.replace("first", "return", 1)),
                          ("sweep", sweep.replace("total 10", "total nan")),
                          ("sweep", sweep.rsplit("\n", 1)[0])):
            with self.subTest(mode=mode), self.assertRaises(ValueError):
                bench.validate_output(mode, bad)

    def test_paired_median_is_not_difference_of_medians(self):
        pairs = [{"old": sample(a), "new": sample(b)} for a, b in ((1, 10), (10, 20), (30, 1))]
        row = bench.summarize(pairs)["cpu_ms"]
        self.assertEqual(row, {"old": 10, "new": 10, "paired_delta": 9})
        for bad in ([], [{"old": sample(1)}], [{"old": sample(2), "new": sample(float("nan"))}]):
            with self.assertRaises(ValueError):
                bench.summarize(bad)

    def test_alternating_order_and_exclusive_output(self):
        with TemporaryDirectory() as tmp, patch.object(bench, "measure", return_value=sample(1)) as run:
            args = self.arguments(Path(tmp))
            bench.run(args)
            self.assertEqual([call.args[4] for call in run.call_args_list], [
                f"{mode}-{group}-{version}" for mode in ("default", "sweep")
                for group, version in (("01", "old"), ("01", "new"), ("02", "new"), ("02", "old"))
            ])
            self.assertIn("峰值工作集", (args.output / "report.md").read_text(encoding="utf-8"))
            self.assertEqual(self.summary(args)["status"], "complete")
            with self.assertRaises(FileExistsError):
                bench.run(args)
            self.assertEqual(run.call_count, 8)

    def test_failed_run_has_no_comparison(self):
        with TemporaryDirectory() as tmp, patch.object(bench, "measure", side_effect=[sample(4), TimeoutError()]):
            args = self.arguments(Path(tmp))
            with self.assertRaises(TimeoutError):
                bench.run(args)
            data = self.summary(args)
            self.assertEqual(data["status"], "incomplete")
            self.assertNotIn("summary", data)
            self.assertEqual(list(data["runs"]["default"][0]), ["old"])

    @staticmethod
    def arguments(root):
        args = argparse.Namespace(output=root / "result", rounds=2, timeout=59, default_only=False)
        for name in ("old", "new", "fixture"):
            path = root / name
            path.write_bytes(name.encode())
            setattr(args, name, path)
        return args

    @staticmethod
    def summary(args):
        return json.loads((args.output / "summary.json").read_text(encoding="utf-8"))
