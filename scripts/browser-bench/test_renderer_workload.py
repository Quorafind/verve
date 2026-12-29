"""不创建浏览器、不访问网络的 Rune 资源指标回归。"""

import json
from pathlib import Path
from queue import Empty
import sys
from tempfile import TemporaryDirectory
from types import SimpleNamespace
import unittest
from unittest.mock import Mock, patch

import renderer_workload as bench
from renderer_process import ProcessTimes


class WorkloadTests(unittest.TestCase):
    def test_isolated_baseline_flag_validates_both_process_trees(self):
        with TemporaryDirectory() as directory:
            root = Path(directory)
            argv = ["workload", "--label", "pair", "--browser", __file__, "--baseline", __file__,
                    "--tabs", "1", "--rounds", "1", "--baseline-renderer-process"]

            def run(win, exe, tabs, isolated, folder, row, **options):
                self.assertIs(isolated, True)
                folder.mkdir()
                (folder / "window.png").write_bytes(b"image")
                row.update(viewport_rect=[0, 0, 1, 1], pixels=[[1, 2, 3]], live_documents=[[1, 1]],
                           idle=dict(processes=[1, 2]))

            diff = dict(above_three=0, max_channel_delta=0, changed=0, pixels=1)
            with (patch.object(sys, "argv", argv), patch.object(bench, "TARGET", root),
                  patch.object(bench, "Windows"), patch.object(bench, "os", SimpleNamespace(name="nt")),
                  patch.object(bench, "run", side_effect=run) as measure, patch("builtins.print"),
                  patch.object(bench, "compare_viewport", return_value=diff)):
                bench.main()
            self.assertEqual(measure.call_count, 2)
            summary = json.loads((root / "pair/summary.json").read_bytes())
            self.assertIs(summary["baseline_renderer_process"], True)
            self.assertIn("两版均启用独立渲染进程", (root / "pair/report.md").read_text(encoding="utf-8"))

    def test_viewport_rect_preserves_fractional_geometry(self):
        rect = [14.5, 29.25, 937.5, 754.75]
        self.assertEqual(bench.viewport_rect(rect), rect)
        for invalid in (None, [0, 0, 90], [0, False, 1, 1], [0, 0, 5, 0],
                        [0, 0, float("nan"), 9], [-1, 0, 1, 1]):
            with self.assertRaises(ValueError):
                bench.viewport_rect(invalid)

    def test_long_idle_changes_only_the_timer_and_its_wait_budget(self):
        short_steps, short_end = bench.script("http://127.0.0.1/", 4)
        long_steps, long_end = bench.script("http://127.0.0.1/", 4, long_idle=True)
        self.assertEqual(short_end, long_end)
        changed = [(a, b) for a, b in zip(short_steps, long_steps, strict=True) if a != b]
        self.assertEqual(len(changed), 1)
        a, b = changed[0]
        self.assertEqual(a["key"], "page-title:Finished 120")
        self.assertEqual(b, {**a, "wait_s": a["wait_s"] + bench.LONG_EXTRA})
        for scenario in ("cards", "gallery"):
            short, images = bench.timed_fixture(scenario, False)
            long, other = bench.timed_fixture(scenario, True)
            self.assertEqual(images, other)
            self.assertEqual(short, long.replace("47750);", "6500);"))
            self.assertEqual(long.count("47750);"), 1)
        self.assertEqual(bench.timed_fixture("cards", False), (bench.HTML, {}))

    @patch("renderer_process.SIZE", (2, 2))
    def test_batch_rgba_preserves_order_duplicates_and_validation(self):
        import struct
        import zlib

        # 第一行原始 RGBA，第二行 Paeth 的两个像素分别参考上方和左侧。
        raw = bytes([0, 10, 20, 30, 255, 11, 21, 31, 255,
                     4, 5, 6, 7, 0, 1, 2, 3, 0])
        chunk = bench.gallery.chunk
        png = (b"\x89PNG\r\n\x1a\n" + chunk(b"IHDR", struct.pack(">IIBBBBB", 2, 2, 8, 6, 0, 0, 0))
               + chunk(b"IDAT", zlib.compress(raw)) + chunk(b"IEND", b""))
        points = [(1, 1), (0, 0), (0, 1), (1, 1)]
        expected = [[16, 28, 40], [10, 20, 30], [15, 26, 37], [16, 28, 40]]
        with patch("renderer_process.zlib.decompress", wraps=zlib.decompress) as decompress:
            self.assertEqual(bench.sample_pixels(png, points), expected)
            decompress.assert_called_once()
        self.assertEqual(bench.pixel(png, 1, 1), expected[0])
        for invalid in ([], [(-1, 0)], [(1, 2)]):
            with self.assertRaises(ValueError):
                bench.sample_pixels(png, invalid)
        with self.assertRaises(ValueError):
            bench.sample_pixels(png[:-1] + b"\x00", points)

    @patch("renderer_process.SIZE", (2, 2))
    def test_viewport_compares_every_rgb_pixel_and_ignores_chrome(self):
        import struct
        import zlib

        def png(channels, delta):
            chunk = bench.gallery.chunk
            header = struct.pack(">IIBBBBB", 2, 2, 8, 6 if channels == 4 else 2, 0, 0, 0)
            chrome = bytes([delta] * channels)
            page = bytes([25, 120 + delta, 89, 255][:channels])
            rows = b"\0" + chrome * 2 + b"\0" + chrome + page
            return (b"\x89PNG\r\n\x1a\n" + chunk(b"IHDR", header) +
                    chunk(b"IDAT", zlib.compress(rows)) + chunk(b"IEND", b""))

        before = png(4, 0)
        for delta in (0, 3, 4):
            self.assertEqual(bench.compare_viewport(before, png(3, delta), [1, 1, 1, 1]),
                             dict(pixels=1, changed=int(delta > 0), max_channel_delta=delta,
                                  above_three=int(delta > 3)))
        for rect in ([1, 1, 2, 2], [0, 0, 0.1, 2]):
            with self.assertRaises(ValueError):
                bench.compare_viewport(before, before, rect)

    def test_gallery_assets_and_probes(self):
        html, images = bench.gallery.fixture(bench.TEMPLATE)
        self.assertEqual((html, images), bench.gallery.fixture(bench.TEMPLATE))
        self.assertEqual(len(set(images.values())), 9)
        self.assertLess(sum(map(len, images.values())), 64 * 1024)
        self.assertEqual(html.count("<img "), 9)
        self.assertIn("!img.complete", html)
        self.assertIn("img.naturalWidth !== 292", html)
        self.assertIn("img.naturalHeight !== 200", html)
        self.assertNotIn("<title>Page TAB</title>", html)
        self.assertIn("<title>Page TAB</title>", bench.HTML)
        self.assertNotIn("<img ", bench.HTML)
        coverage, points = bench.gallery.probes(938, 754)
        self.assertGreater(coverage, 0.74)
        with patch("renderer_process.SIZE", (292, 200)):
            for i, (name, x, y, _) in enumerate(bench.gallery.TILES):
                self.assertIn(f'src="{name}"', html)
                for px, py, rgb in points[2*i:2*i+2]:
                    self.assertEqual(bench.pixel(images[name], px-x, py-y), list(rgb))

    def test_gallery_requires_full_tiles_and_minimum_coverage(self):
        for size in ((900, 754), (938, 720), (1250, 1000)):
            with self.assertRaises(ValueError):
                bench.gallery.probes(*size)

    def test_job_memory_keeps_shared_pages_per_pid_and_reports_missing_extensions(self):
        win = bench.Windows.__new__(bench.Windows)

        def read(handle, pointer, size):
            counters = pointer._obj
            counters.PrivateUsage, counters.WorkingSetSize = handle * 8, 123
            counters.QuotaPagedPoolUsage, counters.QuotaNonPagedPoolUsage = handle, 2
            if handle == 1:
                counters.PrivateWorkingSetSize, counters.SharedCommitUsage = 4, 12
            return True

        win.memory = read
        win.wait = lambda handle, timeout: 258
        win.process_times = lambda handle: ProcessTimes(1, 1, 2)
        result = win.sample({8: 1, 9: 2}, 0)
        self.assertEqual(result["private_bytes"], 24)
        self.assertEqual(result["paged_pool_bytes"], 3)
        self.assertEqual((result["user_ms"], result["kernel_ms"]), (0, 0))
        self.assertEqual(result["nonpaged_pool_bytes"], 4)
        self.assertIsNone(result["private_working_set_bytes"])
        self.assertNotIn("working_set_bytes", result)
        self.assertNotIn("shared_commit_bytes", result)
        self.assertEqual(result["processes"][8]["shared_commit_bytes"], 12)
        self.assertIsNone(result["processes"][9]["shared_commit_bytes"])

    def test_per_process_cpu_rejects_changed_identity_or_decreasing_counters(self):
        start = ProcessTimes(1, 3, 7)
        for end in (ProcessTimes(2, 4, 8), ProcessTimes(1, 2, 9), ProcessTimes(1, 5, 6)):
            with self.assertRaises(ValueError):
                end.since(start)

    def test_complete_cpu_counts_retired_once_and_covers_the_gap(self):
        idle = {"cumulative_cpu_ms": 100, "retired_cpu_ms": 30}
        metrics = bench.cpu_totals(idle, {1: 50, 2: 25}, {1: 80, 2: 60})
        self.assertEqual(metrics, {"gap_cpu_ms": 5, "cpu_ms": 65, "cumulative_cpu_ms": 170})

    def test_peak_uses_one_observation_and_measures_actual_intervals(self):
        win = Mock()
        win.process_times.side_effect = [
            ProcessTimes(1, 3, 7), ProcessTimes(2, 12, 18),
            ProcessTimes(1, 6, 8), ProcessTimes(2, 14, 24),
        ]
        win.memory_usage.side_effect = [
            {"private_bytes": n, "private_working_set_bytes": None}
            for n in (50, 1, 30, 30, 2, 45)
        ]
        win.children.return_value = {2}
        process = Mock(pid=1, args=["browser.exe"])
        process.poll.return_value = None
        process.stats.side_effect = [{"peak_commit_bytes": 85}, {"peak_commit_bytes": 91}]
        go, reply = Mock(), Mock()
        site = SimpleNamespace(events=Mock())
        site.events.get.side_effect = [Empty(), ("done-120-544px", 1.046, reply)]
        idle = {"cumulative_cpu_ms": 44, "retired_cpu_ms": 8}
        with patch.object(bench, "handshake", return_value=(0.9, go)), patch.object(
            bench, "perf_counter", side_effect=[0.998, 1, 1.001, 1.03, 1.031, 1.048]
        ):
            result = bench.animation(win, {1: 10, 2: 20}, site, process, 10, idle, 0.75)
        self.assertEqual(result["peak"], {"private_bytes": 60})
        self.assertEqual(result["peak_samples"]["private_bytes"]["relative_ms"], 30)
        self.assertEqual(result["peak_samples"]["private_bytes"]["processes"][1]["private_bytes"], 30)
        self.assertEqual(result["mean_sample_interval_ms"], 25)
        self.assertEqual(result["max_sample_interval_ms"], 32)
        self.assertEqual(result["gap_elapsed_ms"], 250)
        self.assertEqual(result["elapsed_ms"], 46)
        self.assertEqual(result["cumulative_cpu_ms"], 60)
        self.assertEqual((result["user_ms"], result["kernel_ms"]), (7, 5))
        self.assertEqual(result["cpu_ms"], result["user_ms"] + result["kernel_ms"])
        self.assertEqual(result["processes"][1]["kernel_ms"], 3)
        self.assertEqual(result["processes"][2]["user_ms"], 6)
        self.assertEqual(result["processes"][2]["cumulative_kernel_ms"], 14)
        self.assertEqual(result["job_end"]["peak_commit_bytes"], 91)
        go.set.assert_called_once()
        reply.set.assert_called_once()

    def test_first_run_is_separate_and_paired_delta_uses_each_pair(self):
        pairs = [{"isolated": {"v": a}, "baseline": {"v": b}}
                 for a, b in ((91, 1), (25, 21), (16, 17))]
        rows = bench.metric_cells(pairs, "v", 1)
        self.assertEqual(rows, ["91.00 / 1.00", "20.50 / 19.00", "25.00", "17.00", "4.00"])

    def test_tab_labels_do_not_count_as_live_documents(self):
        threads = [dict(pid=10, tid=20 + i, tab=i, generation=2) for i in (2, 3, 4)]
        expected = [(2, 2, 22), (3, 2, 23), (4, 2, 24)]
        self.assertEqual(bench.live_documents(threads, 4, 10, {}, {10}), expected)
        for bad in (threads[:-1], threads + [threads[0]], [dict(threads[-1], pid=99)]):
            with self.assertRaises(ValueError):
                bench.live_documents(bad, 4, 10, {}, {10})

    def test_document_threads_must_match_renderer_pid_and_generation(self):
        renderers = {11: dict(tab=1, generation=1), 12: dict(tab=2, generation=3)}
        doc = dict(pid=12, tid=88, tab=2, generation=3)
        self.assertEqual(bench.live_documents([doc], 2, 10, renderers, {10, 12}), [(2, 3, 88)])
        for bad in (dict(doc, generation=2), dict(doc, pid=10)):
            with self.assertRaises(ValueError):
                bench.live_documents([bad], 2, 10, renderers, {10, 12})
        with self.assertRaises(ValueError):
            bench.live_documents([doc], 2, 10, renderers, {10, 11, 12})

    def test_image_rows_use_union_and_keep_unknown_separate(self):
        data = dict(total=dict(mapped_bytes=99 * 2**20, union_bytes=8 * 2**20,
                               shared_bytes=0), elapsed_ms=12.125)
        rows = [dict(isolated=dict(idle=dict(images=data)))]
        actual = [bench.metric_cells(rows, key, scale)[2] for _, key, scale in bench.image_metrics()]
        self.assertEqual(actual, ["–", "–", "8.00", "0.00", "12.12"])

    def test_optional_metrics_are_not_reported_as_zero(self):
        pairs = [{"isolated": {"job": {"peak_commit_bytes": 3 * 2**20}}}]
        cells = bench.metric_cells(pairs, "job.peak_commit_bytes", 2**20)
        self.assertEqual(cells, ["3.00 / –", "– / –", "3.00", "–", "–"])
        self.assertEqual(bench.metric_cells(pairs, "rune_first_frame_ms", 1)[2], "–")


if __name__ == "__main__":
    unittest.main()
