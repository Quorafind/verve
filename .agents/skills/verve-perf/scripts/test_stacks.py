"""全部测试在内存中模拟文件，避免生成或覆盖本地采样结果。"""

from contextlib import redirect_stderr, redirect_stdout
from io import StringIO
import json
from pathlib import Path
import unittest
from unittest.mock import patch

import stacks


class Tests(unittest.TestCase):
    def setUp(self):
        self.files = {"起点.folded": "", "旧.folded": "main;fn 2\n",
                      "新.folded": "main;fn 3\nmain;fn 2\nmain;fn;fn;读 布局 4\n"}
        self.out = StringIO()
        self.log = StringIO()

    def open_file(self, path, mode="r", **kwargs):
        if mode == "r":
            return StringIO(self.files[str(path)])
        self.assertEqual(mode, "x")
        if str(path) in self.files:
            raise FileExistsError(str(path))
        self.out.close = lambda: None
        return self.out

    def run_cli(self, *args, dest="结果.speedscope.json"):
        with (patch.object(Path, "open", autospec=True, side_effect=self.open_file),
              redirect_stdout(self.log), redirect_stderr(self.log)):
            stacks.main(["--out", dest, *args])
        return json.loads(self.out.getvalue())

    def test_full_and_interval(self):
        result = self.run_cli("--profile", "首次=旧.folded", "--interval", "增量=旧.folded,新.folded")
        self.assertEqual(result["shared"]["frames"], [{"name": f} for f in ["main", "fn", "读 布局"]])
        first, delta = result["profiles"]
        self.assertEqual(first["weights"], [2])
        self.assertEqual(delta, dict(type="sampled", name="增量", unit="none", startValue=0,
                                    endValue=7, samples=[[0, 1], [0, 1, 1, 2]], weights=[3, 4]))
        report = self.log.getvalue().split("增量 共")[1]
        own, inclusive = report.split("包含子调用 inclusive")
        self.assertRegex(own, r"3\s+42\.9%  fn")
        self.assertRegex(inclusive, r"7\s+100\.0%  fn")

    def test_empty_start_and_unchanged(self):
        result = self.run_cli("--interval", "零=,新.folded", "--interval", "空=起点.folded,新.folded",
                              "--interval", "无变化=新.folded,新.folded")
        self.assertEqual([p["endValue"] for p in result["profiles"]], [9, 9])

    def test_windows_path_and_spaces(self):
        path = r"C:\样本 1\foo=0.folded"
        self.files[path] = "入口;name (a.js:1:5) [T0] 8\n"
        result = self.run_cli("--profile", "样本=" + path, "--profile", "第二份=新.folded")
        self.assertEqual(len(result["profiles"]), 2)
        self.assertEqual(result["shared"]["frames"][1]["name"], "name (a.js:1:5) [T0]")

    def test_non_monotonic(self):
        for text in ["main;fn 1\nmain;other 999", "main;other 999"]:
            self.files["结束"] = text
            with self.subTest(text=text), self.assertRaises(SystemExit):
                self.run_cli("--interval", "检查=旧.folded,结束")
        self.assertIn("非单调", self.log.getvalue())
        self.assertFalse(self.out.getvalue())

    def test_invalid_folded(self):
        for text in ("no-count", "a -1", "a 0", "a 2.3", "a;;b 1", ";b 2", " 123"):
            self.files["坏文件"] = "ok 1\n" + text
            with self.subTest(text=text), self.assertRaises(SystemExit):
                self.run_cli("--profile", "异常=坏文件")
        self.assertIn("坏文件 第 2 行损坏", self.log.getvalue())
        self.assertFalse(self.out.getvalue())

    def test_empty_and_missing_arguments(self):
        for args in [(), ("--profile", "空=起点.folded"), ("--interval", "平=旧.folded,旧.folded"),
                     ("--interval", "无结束=旧.folded,"), ("--profile", "无等号")]:
            with self.subTest(args=args), self.assertRaises(SystemExit):
                self.run_cli(*args)
        self.assertIn("全部样本为空", self.log.getvalue())
        self.assertFalse(self.out.getvalue())

    def test_refuse_overwrite(self):
        with self.assertRaises(SystemExit):
            self.run_cli("--profile", "原始=旧.folded", dest="旧.folded")
        self.assertIn("拒绝覆盖已有文件", self.log.getvalue())
        self.assertEqual(self.files["旧.folded"], "main;fn 2\n")


if __name__ == "__main__":
    unittest.main()
