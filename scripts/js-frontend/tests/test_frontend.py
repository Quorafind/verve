"""只用本地小样本验证分组、计时口径和离线文档处理。"""
import json
from pathlib import Path
import sys
import tempfile
import unittest
from unittest.mock import patch

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
import document
import github
import run


class Sampling(unittest.TestCase):
    def test_balanced_order(self):
        for modes in (run.FRONT, run.EXEC):
            rows = [run.order(modes, i) for i in range(2 * len(modes))]
            for position in zip(*rows):
                self.assertCountEqual(position, modes * 2)

    def test_delta_uses_matching_round_and_excludes_memory_timing(self):
        rows = []
        for mode, times in (("lazy-lazy", [100, 10, 50]), ("full-lazy", [90, 110, 35])):
            for i, us in enumerate(times):
                rows.append(dict(case="react", mode=mode, round=i, us=us, eval_us=us / 2, memory=None))
            rows.append(dict(case="react", mode=mode, round=0, us=10000, eval_us=9000,
                             memory=dict(peak=run.MIB, live=0, peak_ws=None)))
        stats = run.summarize(rows[::-1])["react"]["full-lazy"]
        self.assertEqual(stats["us"], 90)
        self.assertEqual(stats["paired_us"], -10)
        self.assertEqual(stats["paired_eval_us"], -5)
        self.assertEqual(stats["lower_us"], 2)
        self.assertEqual((stats["time_n"], stats["memory_n"]), (3, 1))
        self.assertEqual(stats["peak_mib"], 1)
        self.assertNotIn("peak_ws_mib", stats)

    def test_wrong_binary_and_wrong_lazy_mode(self):
        with patch.object(run.subprocess, "Popen") as popen:
            process = popen.return_value.__enter__.return_value
            process.returncode = 0
            for mode, memory, count, compiled in (
                ("oxc", True, 0, 0), ("full", False, 1, 0), ("lazy-eager", False, 1, 1)
            ):
                data = dict(memory=None, lazy_bodies=count, lazy_compiles=compiled)
                process.communicate.return_value = (json.dumps(data), "")
                with self.assertRaises(ValueError):
                    run.execute("exe", "react", mode, [Path("react.js")], memory)

    def test_reachable_graph_and_mismatched_bytes(self):
        with tempfile.TemporaryDirectory() as name, patch.object(run, "LAB", Path(name)):
            page = run.LAB / "github"
            libraries = run.LAB / "frameworks"
            page.mkdir()
            libraries.mkdir()
            (libraries / "manifest.json").write_text('{"scripts":[]}', encoding="utf-8")
            scripts = []
            for role in ("entry", "dependency", "preload"):
                path = page / (role + ".js")
                path.write_bytes(b"0")
                scripts.append(dict(kind="module", role=role, reachable=role != "preload",
                                    path=path.name, bytes=1, sha256=run.digest(path)))
            data = dict(complete=True, missing=[], failures=[], scripts=scripts)
            (page / "manifest.json").write_text(json.dumps(data), encoding="utf-8")
            sources = run.sources()
            self.assertEqual(sources["github"], [page / "entry.js", page / "dependency.js"])
            self.assertEqual(sources["github-entries"], [page / "entry.js"])
            self.assertEqual(sources["github-preload-only"], [page / "preload.js"])
            (page / "dependency.js").write_bytes(b"1")
            with self.assertRaises(ValueError):
                run.sources()


class Capture(unittest.TestCase):
    def test_do_not_run_page_scripts_twice(self):
        dom = document.Offline()
        dom.feed('<link rel="modulepreload" href="a.js"><script type="module">run()</script>'
                 '<script type="application/json" id="client-env">{"ok":true}</script>'
                 '<p onclick="fire()">A&amp;B</p><img src="external.png">')
        dom.close()
        self.assertEqual(dom.json_count, 1)
        self.assertEqual("".join(dom.parts), '<script type="application/json" id="client-env">'
                         '{"ok":true}</script><p>A&amp;B</p><img>')

    def test_preload_and_json_do_not_count_as_entry(self):
        page = github.Scripts()
        page.feed('<link rel="modulepreload" href="b.js">'
                  '<script type="application/json">{}</script>'
                  '<script type="module" src="a.js"></script>')
        page.close()
        self.assertEqual(page.preloads, [github.HOME + "b.js"])
        self.assertEqual([item["url"] for item in page.tags], [github.HOME + "a.js"])


if __name__ == "__main__":
    unittest.main()
