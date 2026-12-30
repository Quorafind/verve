"""离线模拟样式表、导航及 Job 记录，不启动浏览器或回环服务。"""

import io
import json
from pathlib import Path
from tempfile import TemporaryDirectory
import unittest
from unittest.mock import MagicMock, Mock, patch

import renderer_css as css
from test_renderer_table import CHECKS, OUTPUT, URL, profile


class CssTests(unittest.TestCase):
    def test_custom_settle_does_not_change_other_workloads(self):
        checks = CHECKS.replace("3600", "450")
        out = OUTPUT.replace("3659", "509")
        args = ("done 18 384 163260", out, checks, URL, profile("isolated"), "isolated")
        self.assertEqual(css.verify_visits(*args, settle_ms=450), [3463, 3463])
        with self.assertRaises(ValueError):
            css.verify_visits(*args)
        with self.assertRaises(ValueError):
            css.verify_visits(*args, settle_ms=451)
        with self.assertRaises(ValueError):
            css.verify_visits(args[0], out.replace("509", "508", 1), *args[2:], settle_ms=450)

    def test_inflight_change_keeps_the_replacement_blocking(self):
        row = {"slow.css": 1, "base.css.send": 180, "slow.css.send": 850, "ran": 310,
               "next.css": 188, "next.css.send": 308, "changed": 191}
        self.assertTrue(css.verify_order("href", row, 400, True))
        for key, value in (("slow.css", 182), ("changed", 851), ("ran", 299), ("next.css.send", 890)):
            with self.subTest(key=key), self.assertRaises(ValueError):
                css.verify_order("href", {**row, key: value}, 400, True)
        with self.assertRaises(ValueError):
            css.verify_order("href", row, 270, True)
        row["ran"] = 852
        self.assertFalse(css.verify_order("media", row, 930, False))
        with self.assertRaises(ValueError):
            css.verify_order("media", row, 930, True)

    def test_blocking_and_print_are_mandatory_controls(self):
        row = {"slow.css": 5, "base.css.send": 184, "slow.css.send": 854, "ran": 188}
        self.assertTrue(css.verify_order("print", row, 302, False))
        with self.assertRaises(ValueError):
            css.verify_order("blocking", row, 900, False)
        row["ran"] = 866
        self.assertFalse(css.verify_order("blocking", row, 900, True))
        with self.assertRaises(ValueError):
            css.verify_order("print", row, 900, False)

    def test_two_visits_must_have_their_own_events_and_valid_pixels(self):
        def simulate(folder, title="CSS 192 160", repeat=True, colors=None):
            site = MagicMock(server_port=1234)
            site.__enter__.return_value = site

            def execute(path, name, cmd, *, process_stats, samples):
                self.assertTrue(samples)
                for n in range(2):
                    for route in ("1", "slow.css", "base.css", "ran"):
                        if not repeat and n and route == "ran":
                            continue
                        req = Mock(server=site, path=site.prefix + route, wfile=io.BytesIO())
                        css.Site.do_GET(req)
                        req.send_header.assert_any_call("Cache-Control", "no-store")
                    site.visits[n].update({"base.css.send": 180, "slow.css.send": 850})
                    if "ran" in site.visits[n]:
                        site.visits[n]["ran"] = 190
                process_stats.update(profile("isolated"))
                (path / "final.png").write_bytes(b"example")
                out = OUTPUT.replace(URL, cmd[2]).replace("done 18 384 163260", title)
                checks = CHECKS.replace("3600", "450").replace("load_ms=", "first_text_list_ms=230 load_ms=")
                return out, checks

            with (patch.object(css, "ThreadingHTTPServer", return_value=site),
                  patch.object(css.threading, "Thread"), patch.object(css, "sleep"),
                  patch.object(css, "execute", execute),
                  patch.object(css, "sample_pixels", return_value=colors or [[17, 102, 51], [34, 85, 136]])):
                record = {}
                css.measure(folder, "app", "isolated", "print", css.fixture("print"), record, False)
                return record

        with TemporaryDirectory() as root:
            ok = simulate(Path(root) / "ok")
            self.assertEqual([r["before_slow"] for r in ok["timings"]], [True, True])
            for i, options in enumerate([dict(repeat=False), dict(title="Pending"), dict(colors=[[0, 0, 0]])]):
                with self.subTest(options=options), self.assertRaises(ValueError):
                    simulate(Path(root) / str(i), **options)

    def test_alternation_and_dynamic_gate_are_independent_of_build_mode(self):
        calls = []

        def measure(folder, exe, mode, case, html, record, strict):
            calls.append((exe.name, mode, strict))
            self.assertIn(b"next.css", html)
            row = dict(first_text_ms=400 if strict else 900, before_slow=strict)
            record.update(timings=[row, row], screenshot_sha256="same",
                          cpu_ms=200 if strict else 240, peak_commit_bytes=16 << 20)

        with TemporaryDirectory() as root, patch.object(css, "measure", measure):
            paths = {name: Path(root) / name for name in ("baseline", "isolated")}
            for exe in paths.values():
                exe.write_bytes(exe.name.encode())
            folder = Path(root) / "pair"
            css.compare(folder, paths, 2, ["href"], True, True)
            a, b = ("baseline", "isolated", False), ("isolated", "isolated", True)
            self.assertEqual(calls, [a, b, b, a])
            report = (folder / "report.md").read_text("utf8")
            self.assertIn("-500", report)
            self.assertIn("CPU ms | 240.00 | 200.00 | -40.00", report)
            self.assertEqual(json.loads((folder / "summary.json").read_bytes())["status"], "complete")
