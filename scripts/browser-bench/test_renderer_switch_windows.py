import hashlib
import io
import json
import unittest
from unittest.mock import patch

import renderer_switch_windows as switch
from renderer_switch_windows import STEPS, check_output, observe, report, summarize


def sample(phase, serial, change=None):
    page = dict(url="https://www.python.org/", title="Python", state="complete",
                draft=True, seq=serial, changes=[True, False] * serial, loaded=2, pixels=8080)
    before = {"2": page.copy()}
    page.update(change or {})
    return f"VERVE_SWAP {phase} 1 10 25 2 {json.dumps(page)}\r\n".encode(), before


class SwitchWindowsTests(unittest.TestCase):
    def test_release_time_is_fixed_and_separate_from_switches(self):
        source = switch.APP.read_text(encoding="utf8")
        default = switch.without_capture(source)
        self.assertEqual(switch.live_without_capture(source, 3000), default)
        later = switch.live_without_capture(source, 8000)
        self.assertEqual(later.replace("sleep(8000)", "sleep(3000)"), default)
        self.assertNotEqual(later, default)
        for n in (2999, 8001):
            with self.assertRaises(ValueError):
                switch.live_without_capture(source, n)
        with self.assertRaises(ValueError):
            switch.live_without_capture(source.replace("sleep(3000)", "sleep(8000)"), 8000)

    def test_settling_is_for_live_no_capture_only(self):
        argv = ["test", "--baseline", "old", "--browser", "new", "--label", "settle", "--settle-ms", "8000"]
        for flags in ([], ["--no-capture", "--fixed-github"]):
            with patch("sys.argv", argv + flags), patch("sys.stderr", new_callable=io.StringIO) as errors:
                with self.assertRaises(SystemExit):
                    switch.main()
                self.assertIn("--settle-ms 只支持", errors.getvalue())

    def test_single_process_switch_uses_whole_job_without_fake_renderer_delta(self):
        before = dict(pids=[9] * 4, job={"cpu_ms": 100}, working=2**20,
                      host_working=2**20, renderer_working=None)
        rows = dict(ready=before, single={**before, "job": {"cpu_ms": 105}})
        with patch("renderer_switch_windows.cpu_sample", return_value={"0": {"cpu_ms": 5}}) as read:
            observe("single", rows, b"")
        read.assert_called_once_with([9], {})
        self.assertNotIn("renderer_cpu_ms", rows["single"])
        self.assertNotIn("host_cpu_ms", rows["single"])
        self.assertEqual(rows["single"]["cpu_ms"], 5)
        candidate = dict(ready=dict(pids=[9, 10, 11, 12], working=4*2**20,
                                    host_working=2**20, renderer_working=3*2**20))
        text = report([dict(baseline=rows, isolated=candidate)])
        self.assertIn("| 三窗显示 | 整树驻留 MiB | 1.00 | 4.00 | 3.00 |", text)
        self.assertIn("| 三窗显示 | 宿主驻留 MiB | – | 1.00 | – |", text)
        self.assertIn("| 三窗显示 | 渲染器合计驻留 MiB | – | 3.00 | – |", text)

    def test_switch_cpu_keeps_job_and_per_process_deltas_separate(self):
        pids = [9, 10, 11, 12]
        rows = dict(ready={"cpu": {"0": {"total_ms": 85}}, "job": {"cpu_ms": 100}},
                    single=dict(pids=pids, job={"cpu_ms": 200}, working=1024, renderer_working=768))
        cpu = {str(i): {"cpu_ms": n} for i, n in enumerate([55, 13, 14, 19])}
        with patch("renderer_switch_windows.cpu_sample", return_value=cpu) as read:
            observe("single", rows, b"")
        read.assert_called_once_with(pids, rows["ready"]["cpu"])
        self.assertEqual(rows["single"]["cpu_ms"], 100)
        self.assertEqual(rows["single"]["host_cpu_ms"], 55)
        self.assertEqual(rows["single"]["renderer_cpu_ms"], 46)

    def test_only_fresh_frame_with_original_document_and_selection_is_accepted(self):
        phase = "python_second"
        raw, pages = sample(phase, 2)
        self.assertEqual(check_output(raw, phase, pages)[0]["pixel_ms"], 25)
        for bad in (raw + raw, raw.replace(b"10 25", b"30 25"), raw.replace(b"25 2 ", b"25 0 "),
                    raw.replace(b"second 1", b"second 2"), b""):
            with self.assertRaises(ValueError):
                check_output(bad, phase, pages)
        for change in (dict(seq=1), dict(draft=False), dict(changes=[]), dict(title="changed"),
                       dict(loaded=1), dict(pixels=5), dict(url="https://other.example/")):
            with self.subTest(change=change), self.assertRaises(ValueError):
                check_output(sample(phase, 2, change)[0], phase, pages)

    def test_initial_and_repeated_switches_have_separate_totals(self):
        rows = {s: dict(cpu_ms=i, host_cpu_ms=2, renderer_cpu_ms=3, working=100+i, checks=[dict(script_ms=i, pixel_ms=2*i)])
                for i, s in enumerate(STEPS, 1)}
        summary = summarize(rows)
        self.assertEqual(summary["switch"]["cpu_ms"], 45)
        self.assertEqual(summary["repeat"]["host_cpu_ms"], 12)
        self.assertEqual(summary["switch"]["renderer_cpu_ms"], 27)
        self.assertEqual(summary["first"]["max_pixel_ms"], 6)
        self.assertEqual(summary["repeat"]["cpu_ms"], 39)
        self.assertEqual(summary["repeat"]["pixel_ms"], 13)
        self.assertEqual(summary["switch"]["max_working"], 109)


def particle_output(animated, *, index=1, changed=6, clock=290, visible=True, others=0):
    def frame(after):
        dots = [dict(opacity=.7 if animated and after and i < changed else .5,
                     transform="none", visible=visible,
                     clock=(clock if after else 90) if animated else None)
                for i in range(6)]
        return dict(dots=dots, hidden=False, running=6 if animated else 0, others=others)

    data = dict(firstMs=90, lastMs=290, before=frame(False), after=frame(True))
    return f"VERVE_PARTICLES python_first {index} {json.dumps(data)}\r\n".encode()


class ParticleWindowsTests(unittest.TestCase):
    @unittest.skipUnless((switch.DATA / "fixtures" / "github-home-v1.html.txt").is_file(),
                         "需要本地 GitHub 清理片段")
    def test_only_animation_declaration_changes(self):
        animated, a = switch.particle_sample("animated")
        static, b = switch.particle_sample("static")
        for body, meta in ((animated, a), (static, b)):
            self.assertEqual(meta["base_sample"], switch.STATIC_HASH)
            self.assertEqual(meta["sample"], hashlib.sha256(body).hexdigest())
            self.assertEqual(meta["bytes"], len(body))
            self.assertEqual(body.count(b'id="verve-particles"'), 1)
        self.assertEqual(a["png"], b["png"])
        self.assertNotEqual(a["sample"], b["sample"])
        self.assertEqual(animated.replace(
            b"animation: verveParticleDrift 1500ms linear infinite alternate !important;",
            b"animation: none !important;", 1), static)

    def test_samples_only_after_first_script_reply(self):
        urls = [f"http://127.0.0.1:43210{path}" for path in switch.FIXED_PATHS]
        base = switch.fixed_app(urls)
        self.assertNotIn("VERVE_PARTICLES", base)
        self.assertIn("capturePage", base)
        script = switch.particle_app(base)
        self.assertNotIn("capturePage", script)
        self.assertIn("VERVE_SCRIPT", script)
        self.assertIn("VERVE_PARTICLES", script)
        self.assertIn("doc === document", script)
        self.assertLess(script.index("await fresh(wins[i]"), script.index("await inspectParticles"))
        self.assertLess(script.index("await inspectParticles"), script.index("await sample(name"))

    def test_static_and_animated_have_distinct_proofs(self):
        for mode, active in (("static", False), ("animated", True)):
            raw = particle_output(active)
            row = switch.check_particles(raw, "python_first", mode)
            self.assertEqual(row["changed"], 6 if active else 0)
            for bad in (raw + raw, particle_output(not active), particle_output(active, index=2),
                        particle_output(active, visible=False), particle_output(active, others=1)):
                with self.assertRaises(ValueError):
                    switch.check_particles(bad, "python_first", mode)
        for args in (dict(changed=3), dict(clock=90)):
            with self.subTest(args=args), self.assertRaises(ValueError):
                switch.check_particles(particle_output(True, **args), "python_first", "animated")

    def test_particles_require_controlled_no_capture_mode(self):
        argv = ["test", "--baseline", "old", "--browser", "new", "--label", "particles",
                "--particles", "animated"]
        for flags in (["--fixed-github"], ["--no-capture"],
                      ["--fixed-github", "--no-capture", "--disable-css-animations"]):
            with patch("sys.argv", argv + flags), patch("sys.stderr", new_callable=io.StringIO) as errors:
                with self.assertRaises(SystemExit):
                    switch.main()
                self.assertIn("--particles 要求", errors.getvalue())
