"""离线验证 WebGL 专项的逐段计数、像素摘要和整树统计。"""

import json
import unittest

import renderer_webgl as gl


def record(phase, **changes):
    stats = {**gl.EXPECTED[phase], **changes}
    return f"VERVE_WEBGL {phase} 32 {json.dumps(stats)}\r\n".encode()


def run(single=False, scale=1):
    rows, output = {}, b""
    for i, phase in enumerate(gl.STAGES, 1):
        output += record(phase)
        job = dict(cpu_ms=i * scale * 30, user_ms=i * scale * 20, kernel_ms=i * scale * 10)
        rows[phase] = dict(job=job, working=20 << 20, renderer_working=None if single else 9 << 20,
                           pids=[20, 20 if single else 30])
        gl.observe(phase, rows, output)
    rows["job"] = dict(job, peak_commit_bytes=33 << 20)
    return rows


class WebGLTest(unittest.TestCase):
    def test_counts_and_ordered_pixel_hashes(self):
        rows = run()
        timed = [rows[name]["checks"] for name in ("image", "subimage", "draw")]
        self.assertEqual([sum(s[key] for s in timed) for key in ("image", "subimage", "draws", "reads", "pixels")],
                         [512, 512, 3072, 48, 12288])
        self.assertEqual([rows[p]["checks"]["hash"] for p in gl.STAGES],
                         [12861440, 824213504, 3028254720, 2676031488])
        self.assertEqual(rows["ready"]["checks"]["draws"], 5)

    def test_rejects_bad_counts_stale_pixels_and_malformed_phases(self):
        for key in gl.EXPECTED["ready"]:
            with self.subTest(key=key), self.assertRaises(ValueError):
                gl.verify("ready", record("ready", **{key: 0}))
        ready, image = record("ready"), record("image")
        for output in (image, ready + ready + image, image + ready, ready + b"VERVE_WEBGL bad\n",
                       ready + record("image", hash=gl.EXPECTED["subimage"]["hash"]),
                       ready + image.replace(b" 32 ", b" -1 "), ready + record("image", subimage=False)):
            with self.assertRaises(ValueError):
                gl.verify("image", output)

    def test_job_delta_excludes_warmup_and_reports_single_process(self):
        one, many = run(True), run(False, 2)
        self.assertEqual(one["timed"], dict(cpu_ms=90, user_ms=60, kernel_ms=30))
        self.assertEqual(many["image"]["cpu_ms"], 60)
        text = gl.report([dict(baseline=one, isolated=many), dict(isolated=many, baseline=one)])
        self.assertIn("基线为单进程", text)
        self.assertIn("| 预热后三段 | 整树 CPU ms | 90.00 | 180.00 | 90.00 |", text)
        self.assertIn("| 全程 | 同时提交峰值 MiB | 33.00 | 33.00 | 0.00 |", text)

    def test_rejects_rolled_back_inconsistent_or_missing_job_samples(self):
        for changes in (dict(kernel_ms=9, cpu_ms=49), dict(cpu_ms=61)):
            rows = run()
            rows["image"]["job"].update(changes)
            with self.assertRaises(ValueError):
                gl.observe("image", rows, record("ready") + record("image"))
        rows = run()
        rows["image"]["renderer_working"] = None
        with self.assertRaises(ValueError):
            gl.observe("image", rows, record("ready") + record("image"))
