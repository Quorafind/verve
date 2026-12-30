import ctypes as ct
from struct import pack
import unittest
from unittest.mock import MagicMock, patch
import zlib

import renderer_revisit_cost as cost
from renderer_gallery import chunk
from test_github_metrics import STDERR, STDOUT


def row(birth, cycles, user, kernel=0, exited=0):
    return dict(created=birth, cycles=cycles, user=user, kernel=kernel, exited=exited)


def records():
    # PID 非顺序分配。复访渲染器在首访结束采样时尚未创建。
    host, first, repeat = 55, 79, 11
    first_exit = row(20, 825, 10000, 500, 65)
    cuts = {
        1: dict(before={host: row(10, 100, 200), first: row(20, 800, 10000)},
                after={host: row(10, 101, 200), first: row(20, 815, 10000, 300)}),
        2: dict(before={host: row(10, 160, 300), first: first_exit, repeat: row(50, 710, 8000)},
                after={host: row(10, 171, 400), first: first_exit, repeat: row(50, 720, 8000)}),
    }
    final = {host: row(10, 250, 500, 100, 95), first: first_exit, repeat: row(50, 750, 9000, 0, 90)}
    return [host, first, repeat], cuts, final


class RevisitCostTest(unittest.TestCase):
    def test_live_requires_both_visits_full_window_and_expected_png(self):
        out = STDOUT.replace("elapsed_ms=990", "elapsed_ms=6700")
        err = STDERR.replace("settle_ms=790", "settle_ms=6500")
        png = (b"\x89PNG\r\n\x1a\n" + chunk(b"IHDR", pack(">IIBBBBB", 1280, 800, 8, 2, 0, 0, 0))
               + chunk(b"IDAT", zlib.compress(bytes(800 * (1 + 1280 * 3)))) + chunk(b"IEND", b""))
        visits = cost.verify_live(out, err, png)
        self.assertEqual([v["pass"] for v in visits], [1, 2])
        for args in ((out.replace("6700", "6699", 1), err, png), (out, STDERR, png),
                     (out, err.replace("pass=2", "pass=1"), png),
                     (out.replace("sandbox_clean=true", "sandbox_clean=false"), err, png),
                     (out, err, png[:-1]), (out, err, png.replace(b"\x05", b"\x04")),
                     (out, err, png.replace(b"IDAT", b"IdAT"))):
            with self.assertRaises(ValueError):
                cost.verify_live(*args)

    def test_live_command_does_not_start_loopback_server(self):
        folder = MagicMock()
        record = {}
        with patch.object(cost, "ThreadingHTTPServer") as server, patch.object(cost, "BrowserJob") as job, \
                patch.object(cost, "observe"), patch.object(cost, "verify_live", return_value=[1, 2]), \
                patch.object(cost.home, "digest", return_value="sha"):
            cost.measure(folder, "browser", None, record)
        server.assert_not_called()
        self.assertEqual(job.call_args.args[2], [
            "browser", "--check", "https://github.com/", "--timings", "--web-fonts", "--repeat-once",
            "--viewport", "1280x800", "--timeout", "26", "--settle-ms", "6500", "--screenshot", "final.png"])
        self.assertEqual(record, dict(visits=[1, 2], screenshot_sha256="sha"))

    def test_fixed_mode_keeps_loopback_and_static_page_checks(self):
        record = {}
        with (patch.object(cost, "ThreadingHTTPServer") as server, patch.object(cost.threading, "Thread"),
              patch.object(cost, "BrowserJob") as job, patch.object(cost, "observe"),
              patch.object(cost, "verify_github", return_value=6686) as verify,
              patch.object(cost, "verify_live") as live, patch.object(cost.home, "digest", return_value="sha")):
            site = server.return_value.__enter__.return_value
            site.server_port = 8765
            cost.measure(MagicMock(), "browser", b"fixture", record)
        cmd = job.call_args.args[2]
        self.assertTrue(cmd[2].startswith("http://127.0.0.1:8765/"))
        self.assertEqual(cmd[8:12], ["--timeout", "12", "--settle-ms", str(cost.SETTLE_MS)])
        self.assertEqual(site.fixture, b"fixture")
        self.assertEqual(verify.call_args.args[2:], (cmd[2], record, "isolated"))
        live.assert_not_called()
        self.assertEqual((record["paint_items"], record["screenshot_sha256"]), (6686, "sha"))

    def test_cumulative_segments_are_paired_before_medians(self):
        def sample(first, middle, last):
            window = {1: (1, row(5, first, 10000 * first)),
                      3: (3, row(5, first + middle, 10000 * (first + middle)))}
            total = first + middle + last
            result = cost.split_window(window, row(5, total, 10000 * total))
            return dict(processes=dict(host={}, first={}, repeat=result))

        # 每个独立区间的差值中位数都是 0，不能先取分段中位数再相加。
        runs = [dict(baseline=sample(1, 1, 1), isolated=sample(*values))
                for values in [(11, 1, 11), (1, 11, 1), (1, 1, 1)]]
        runs.extend([dict(baseline=sample(50, 60, 70)), dict(isolated=sample(10, 20, 30))])
        report = cost.report(dict(runs=runs, url="https://github.com/"))
        self.assertIn("公开首页", report)
        self.assertIn("3/5", report)
        for segment in ("前 3 秒合计", "1 秒至标记前合计"):
            self.assertIn(f"| 复访渲染器 | {segment} | CPU ms | 2.00 | 12.00 | 10.00 |", report)
            self.assertIn(f"| 复访渲染器 | {segment} | 读次数 | – | – | – |", report)

    def test_io_counters_include_bytes_and_fail_closed_on_error_or_rollback(self):
        def read(handle, output):
            sample = ct.cast(output, ct.POINTER(ct.c_uint64))
            for i in range(6):
                sample[i] = handle * (i + 1)
            return handle != 0

        previous, errors = {}, {}
        self.assertEqual(ct.sizeof(cost.IoCounters), 48)
        first = cost.read_io(read, 1, 33, previous, errors)
        third = cost.read_io(read, 3, 33, previous, errors)
        self.assertEqual(first, dict(read_ops=1, write_ops=2, read_bytes=4, write_bytes=5))
        window = {1: (1, dict(row(1, 1, 1), io=first)), 3: (3, dict(row(1, 3, 3), io=third))}
        result = cost.split_window(window, dict(row(1, 5, 5), io=None))
        self.assertEqual(result["middle"]["write_bytes"], 10)
        self.assertEqual(result["first_three"]["read_ops"], 3)
        self.assertIsNone(result["after_first"]["write_ops"])
        self.assertIsNone(cost.read_io(read, 2, 33, previous, errors))
        self.assertIsNone(cost.read_io(read, 4, 33, previous, errors))
        self.assertIn("回退", errors[33])
        with patch.object(ct, "get_last_error", return_value=5, create=True):
            self.assertIsNone(cost.read_io(read, 0, 22, previous, errors))
        self.assertIn("错误 5", errors[22])
        self.assertEqual(cost.read_io(read, 1, 11, previous, errors), first)

    def test_windows_use_first_crossing_and_keep_startup(self):
        windows = {}
        for age, cycles in [(0, 9), (0.99, 12), (1.005, 15), (1.01, 17), (3.003, 31)]:
            cost.note_window(windows, 79, 10 + age, row(20, cycles, cycles))
        result = cost.split_window(windows[79], row(20, 40, 40))
        self.assertEqual(result["sample_ms"], [1005, 3003])
        self.assertEqual([result[k]["cycles"] for k in ("first_second", "middle", "remaining")],
                         [15, 16, 9])

    def test_short_startup_keeps_creation_and_excludes_late_crossings(self):
        for crossing in (0.109, 0.121):
            windows = {}
            for t, n in [(0, 3), (0.090, 5), (crossing, 8), (0.15, 9), (1, 14), (3.01, 33)]:
                cost.note_window(windows, 7, t, row(18, n, n, n))
            result = cost.split_window(windows[7], row(18, 40, 40, 40))
            self.assertEqual(result["first_second"]["cycles"], 14)
            if crossing > 0.120:
                self.assertNotIn("startup", result)
                continue
            self.assertEqual(result["startup_sample_ms"], 109)
            self.assertEqual([result[k]["cycles"] for k in ("on_discovery", "startup", "after_startup")],
                             [3, 8, 6])
            windows[7]["seen"] = row(18, 10, 10)
            with self.assertRaises(ValueError):
                cost.split_window(windows[7], row(18, 40, 40, 40))

    def test_window_omits_blind_cuts_and_rejects_identity_change(self):
        windows = {}
        for age in (0, 1, 3.2):
            cost.note_window(windows, 11, age, row(8, 10, 20))
        end = row(8, 12, 30)
        self.assertFalse(cost.split_window({}, end))
        self.assertFalse(cost.split_window(windows[11], end))
        windows[11][3] = (3, row(9, 11, 20))
        with self.assertRaises(ValueError):
            cost.split_window(windows[11], end)

    def test_keep_retired_worker_and_bound_marker_cost(self):
        data = cost.split_processes(*records())
        self.assertEqual(data["first"]["revisit"]["cycles"], 25)
        self.assertEqual(data["first"]["revisit"]["cpu_ms"], 0.05)
        self.assertEqual(data["first"]["after_min"]["cycles"], 10)
        self.assertEqual(data["first"]["after_max"]["cycles"], 25)
        self.assertEqual(data["first"]["tail"]["cycles"], 0)
        self.assertEqual(data["repeat"]["revisit"]["cycles"], 710)
        self.assertEqual(data["repeat"]["tail"]["cycles"], 40)
        self.assertEqual(data["repeat"]["after_min"]["cycles"], 30)
        self.assertEqual(data["host"]["revisit"]["cycles"], 60)
        for entry in data.values():
            for metric in ("cycles", "cpu_ms", "user_ms", "kernel_ms"):
                total = sum(entry[key][metric] for key in ("initial", "revisit", "tail") if key in entry)
                self.assertAlmostEqual(total, entry["total"][metric])
        sample = dict(processes=data)
        report = cost.report(dict(runs=[dict(baseline=sample, isolated=sample)]))
        self.assertIn("| 首访渲染器 | 复访段 | CPU ms | 0.05 | 0.05 | 0.00 |", report)
        self.assertIn("| 首访渲染器 | 复访段 | 内核态 ms | 0.05 | 0.05 | 0.00 |", report)
        self.assertIn("| 首访渲染器 | 复访段 | 用户态 ms | 0.00 | 0.00 | 0.00 |", report)
        self.assertNotIn("| 复访渲染器 | 首访段", report)

    def test_reject_replacement_backwards_counter_or_unfinished_lifetime(self):
        for change in (dict(created=51), dict(cycles=700), dict(user=7000), dict(exited=0)):
            pids, cuts, final = records()
            final[11].update(change)
            with self.subTest(change=change), self.assertRaises(ValueError):
                cost.split_processes(pids, cuts, final)

    def test_reject_missing_worker_marker_or_extra_process(self):
        pids, cuts, final = records()
        for ids, events, result in ((pids, {1: cuts[1]}, final), (pids, cuts, {**final, 17: final[79]}),
                                    ([55, 79, 79], cuts, final), (pids[::-1], cuts, final)):
            with self.assertRaises(ValueError):
                cost.split_processes(ids, events, result)
        cuts[2]["before"].pop(79)
        with self.assertRaises(ValueError):
            cost.split_processes(pids, cuts, final)
