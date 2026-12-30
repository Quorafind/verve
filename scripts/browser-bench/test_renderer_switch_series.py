import json
from pathlib import Path
from tempfile import TemporaryDirectory
from types import SimpleNamespace
import unittest
from unittest.mock import patch

import renderer_switch_series as series
from test_renderer_switch_cohorts import with_counters


class SeriesTest(unittest.TestCase):
    def setUp(self):
        temp = TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        base = Path(temp.name)
        self.args = SimpleNamespace(label="batch", baseline=base / "old", browser=base / "new",
                                    rounds=4, baseline_renderer_process=False)
        self.args.baseline.write_bytes(b"old")
        self.args.browser.write_bytes(b"new")
        self.root = base / self.args.label
        self.calls = []
        self.effects = {}
        self.enterContext(patch.object(series, "TARGET", base))
        self.enterContext(patch.object(series, "print"))
        self.enterContext(patch.object(series, "sleep"))
        self.enterContext(patch.object(series, "measure", side_effect=self.measure))

    def measure(self, side, exe, isolated, graphical, *, app, stages, observe):
        key = side.relative_to(self.root).as_posix()
        self.calls.append(key)
        side.mkdir()
        self.assertTrue(graphical)
        self.assertEqual(exe, self.args.browser if side.name == "isolated" else self.args.baseline)
        self.assertIs(stages, series.switch.STAGES)
        self.assertIs(observe.func, series.switch.observe)
        self.assertEqual(observe.keywords, {"no_capture": True})
        self.assertEqual(app.read_text(encoding="utf8"), series.switch.live_without_capture(
            series.switch.APP.read_text(encoding="utf8"), 3000))
        row = with_counters()["runs"][0]["isolated" if isolated else "baseline"]
        if key in self.effects:
            self.effects[key](row, side)
        return row

    def data(self, name="series.json"):
        return json.loads((self.root / name).read_bytes())

    def test_alternating_after_failure_no_repair(self):
        def crash(row, side):
            (side / "err.txt").write_bytes(b"webContents 3 is gone: Crashed\nprivate")
            raise ValueError("private")

        self.effects["02/isolated"] = crash
        self.effects["03/baseline"] = lambda row, _: row["ready"].update(pids=[1, 2, 3, 4])
        self.effects["04/baseline"] = lambda row, _: row["ready"]["pages"]["1"].update(elements=800)
        self.assertEqual(series.run(self.args), "partial")
        self.assertEqual(self.calls, ["01/baseline", "01/isolated", "02/isolated", "02/baseline",
                                     "03/baseline", "03/isolated", "04/isolated", "04/baseline"])
        self.assertEqual(self.data()["completed"], 2)
        self.assertEqual(list(self.data("02/summary.json")["runs"][0]), ["baseline"])
        self.assertEqual(list(self.data("03/summary.json")["runs"][0]), ["isolated"])
        text = (self.root / "report.md").read_text(encoding="utf8")
        for fragment in ("纳入 2/4", "Wikipedia 渲染器异常退出", "全部（2/2 对）", "元素相同（1/2 对）"):
            self.assertIn(fragment, text)
        self.assertNotIn("private", text + str(self.data()))

    def test_both_isolated(self):
        self.args.baseline_renderer_process = True
        self.assertEqual(series.run(self.args), "complete")
        self.assertEqual(self.data()["completed"], 4)
        self.assertEqual(self.data()["sha256"]["app"], series.digest(self.root / "no-capture.js"))
        with self.assertRaises(FileExistsError):
            series.run(self.args)

    def test_completed_count_persisted_before_next_pair(self):
        self.args.rounds = 2
        snapshots = []
        self.effects["02/isolated"] = lambda row, side: snapshots.append(self.data())
        self.assertEqual(series.run(self.args), "complete")
        self.assertEqual(snapshots[0]["status"], "running")
        self.assertEqual(snapshots[0]["completed"], 1)

    def test_page_error_does_not_copy_payload(self):
        error = ValueError("ready GitHub 网页未通过内容校验 {'title':'private'}")
        self.assertEqual(series.reason(error, self.root), "ready GitHub 网页未通过内容校验")

    def test_changed_app_aborts(self):
        self.effects["01/baseline"] = lambda row, _: (self.root / "no-capture.js").write_text("changed")
        with self.assertRaisesRegex(ValueError, "摘要"):
            series.run(self.args)
        self.assertEqual(self.data()["status"], "invalid")
        self.assertEqual(len(self.calls), 1)

    def test_no_valid_pair(self):
        self.args.rounds = 1
        self.effects["01/baseline"] = lambda row, _: row["awake"]["job"].update(cpu_ms=0)
        self.effects["01/isolated"] = lambda row, _: row["ready"]["pages"]["1"].update(draft=False)
        self.assertEqual(series.run(self.args), "failed")
        self.assertEqual(len(self.data()["rounds"][0]["errors"]), 2)
        self.assertIn("纳入 0/1", (self.root / "report.md").read_text(encoding="utf8"))


if __name__ == "__main__":
    unittest.main()
