import hashlib
import io
import json
import unittest
from unittest.mock import patch

import renderer_switch_windows as switch

URLS = ["http://127.0.0.1:12345" + path for path in switch.FIXED_PATHS]


def records(**changes):
    rows = []
    for i, url in enumerate(URLS):
        page = dict(url=url, title="GitHub fixed", state="complete", elements=1935,
                    links=147, scripts=1, images=22, loaded=1, pixels=1024*768,
                    draft=True, changes=[], seq=0)
        if i == 1:
            page.update(changes)
        rows.append(f"VERVE_PAGE visible {i} {json.dumps(page)}\n")
    return "".join(rows).encode()


class FixedSwitchTest(unittest.TestCase):
    @unittest.skipUnless((switch.DATA / "fixtures" / "github-home-v1.html.txt").is_file(),
                         "需要 github_home.py 生成的固定片段")
    def test_reproduce_both_recorded_bodies(self):
        normal, a = switch.fixed_sample(False)
        static, b = switch.fixed_sample(True)
        self.assertEqual(hashlib.sha256(normal).hexdigest(),
                         "7ba3da5af8365d99d2ef94213c86061af9eacf384fe3f66f56910b15466ba529")
        self.assertEqual(hashlib.sha256(static).hexdigest(),
                         "f5c456136654a797e57176f95857dc441c31dd975907b3d923032198df06112a")
        self.assertEqual(a["source"], b["source"])
        self.assertEqual(a["png"], b["png"])
        self.assertFalse(a["disable_css_animations"])
        self.assertTrue(b["disable_css_animations"])
        self.assertEqual(normal, static.replace(
            b"<style>*,*::before,*::after{animation:none!important;transition:none!important}</style>", b"", 1))

    def test_local_script_and_per_launch_requests(self):
        script = switch.fixed_app(URLS)
        self.assertNotIn("https://", script)
        for url in URLS:
            self.assertEqual(script.count(url), 1)
        counts = dict.fromkeys(switch.FIXED_PATHS, 2)
        switch.verify_requests(counts, 2)
        for n in (1, 3):
            with self.assertRaises(ValueError):
                switch.verify_requests({**counts, "/case-2": n}, 2)

    def test_every_window_must_have_one_image_and_intact_draft(self):
        self.assertEqual(switch.fixed_pages(records(), URLS)["2"]["url"], URLS[1])
        for change in (dict(pixels=1024), dict(loaded=2), dict(scripts=2),
                       dict(draft=False), dict(seq=1), dict(changes=[True, False]), dict(url=URLS[2])):
            with self.subTest(change=change), self.assertRaises(ValueError):
                switch.fixed_pages(records(**change), URLS)

    def test_recheck_pixels_after_switch(self):
        pages = switch.fixed_pages(records(), URLS)
        page = dict(pages["2"], changes=[True, False], seq=1, pixels=1024*768 + 1)
        raw = f"VERVE_SWAP python_first 1 10 20 2 {json.dumps(page)}\n".encode()
        rows = dict(ready=dict(pages=pages), single=dict(job=dict(cpu_ms=10)),
                    python_first=dict(pids=[1, 1, 1, 1], working=1024, job=dict(cpu_ms=30)))
        with patch.object(switch, "cpu_sample", return_value={}), self.assertRaisesRegex(ValueError, "图片"):
            switch.observe("python_first", rows, raw, fixed_urls=URLS)

    def test_no_live_animation_override(self):
        argv = ["test", "--baseline", "old", "--browser", "new", "--label", "fixed-test",
                "--disable-css-animations"]
        with patch("sys.argv", argv), patch("sys.stderr", new_callable=io.StringIO) as errors:
            with self.assertRaises(SystemExit):
                switch.main()
            self.assertIn("仅用于 --fixed-github", errors.getvalue())

    def test_no_capture_omits_software_readback_but_keeps_validation(self):
        for source in (switch.APP.read_text(encoding="utf8"), switch.fixed_app(URLS)):
            script = switch.without_capture(source)
            self.assertNotIn("capturePage", script)
            self.assertIn("VERVE_SCRIPT", script)
            self.assertIn("__verveSwitchCheck()", script)
            self.assertIn("await sample('awake'", script)
            with self.assertRaises(ValueError):
                switch.without_capture(script)
        pages = switch.fixed_pages(records(), URLS)
        page = dict(pages["2"], seq=1, changes=[True, False])
        raw = f"VERVE_SCRIPT python_first 1 10 {json.dumps(page)}\n".encode()
        checks = switch.check_output(raw, "python_first", pages, no_capture=True)
        self.assertEqual(checks, [dict(page=page, script_ms=10, index=1)])
        with self.assertRaises(ValueError):
            switch.check_output(raw, "python_first", pages)
        with self.assertRaises(ValueError):
            switch.check_output(raw.replace(b"true", b"false"), "python_first", pages, no_capture=True)

    def test_no_capture_cannot_report_pixel_times(self):
        rows = {name: dict(checks=[dict(script_ms=i)], cpu_ms=3, working=1)
                for i, name in enumerate(switch.STEPS, 1)}
        rows.update(switch.summarize(rows, no_capture=True))
        self.assertEqual(rows["switch"]["max_script_ms"], 9)
        self.assertNotIn("pixel_ms", rows["switch"])
        rows["ready"] = dict(pids=[7] * 4)
        report = switch.report([dict(baseline=rows, isolated=rows)], no_capture=True)
        self.assertIn("不调用 capturePage", report)
        self.assertNotIn("新色块", report)
