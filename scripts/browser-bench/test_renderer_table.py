"""动态数据表离线校验。用固定结果模拟浏览器运行，禁止发起实际请求。"""

import hashlib
import io
import json
from pathlib import Path
from tempfile import TemporaryDirectory
import unittest
from unittest.mock import Mock, patch

import renderer_table as table
import renderer_samples


URL = "http://127.0.0.1:1234/example/1"
OUTPUT = (f'url={URL} final_url={URL} title="done 18 384 163260" '
          'elapsed_ms=3659 paint_items=3463 sandbox_clean=true\n') * 2
SIGNAL = "completed-18-384-163260"
GITHUB_OUTPUT = OUTPUT.replace("done 18 384 163260", "127.0.0.1").replace("3463", "6671")
CHECKS = ("[check] pass=1 commit_ms=4 load_ms=59 display_revisions=19 settle_ms=3600\n"
          "[trace] timing details\n"
          "[check] pass=2 commit_ms=2 load_ms=32 display_revisions=19 settle_ms=3600\n"
          "[check] screenshot_and_png_ms=12\n")


def profile(mode):
    rows = [(40, (i * 10_000, i * 2_500), (8 << 20, (1 if i <= 40 else 2) << 20)) for i in range(1, 81)]
    rows.append((10, (900_000, 200_000), None))
    return dict(process_count=3 if mode == "isolated" else 1, cpu_ms=110,
                user_ms=90, kernel_ms=20, peak_commit_bytes=10 << 20,
                samples=renderer_samples.report(rows, [(1, 40), (2, 80)], 0, 0))


class ModuleTests(unittest.TestCase):
    def test_count_only_exact_script_routes_and_reject_extras(self):
        site = Mock(prefix="/example/", fixture=table.modules.pages(), counts={},
                    lock=table.threading.Lock())
        for _ in range(2):
            for name, (mime, data) in site.fixture.items():
                request = Mock(server=site, path=site.prefix + name, wfile=io.BytesIO())
                table.ModuleSite.do_GET(request)
                self.assertEqual(request.wfile.getvalue(), data)
                request.send_header.assert_any_call("Content-Type", mime)
                request.send_header.assert_any_call("Cache-Control", "no-store")
        table.modules.verify_requests(site.counts)
        for route in ("/other/1", "/example/classic.js", "/example/1?x"):
            request = Mock(server=site, path=route)
            table.ModuleSite.do_GET(request)
            request.send_error.assert_called_once_with(404)
        with self.assertRaises(ValueError):
            table.modules.verify_requests(site.counts)

    def test_loaded_resources_need_two_full_executions(self):
        stats = dict(profile("isolated"), resources=dict.fromkeys(table.modules.pages(), 2))
        out = OUTPUT.replace("done 18 384 163260", table.modules.EXPECTED_TITLE)
        self.assertEqual(table.verify_modules(out, CHECKS, URL, stats, "isolated"), 3463)
        for bad in (out.replace(table.modules.EXPECTED_TITLE, "Pending", 1), out.replace("3463", "3450", 1)):
            with self.assertRaises(ValueError):
                table.verify_modules(bad, CHECKS, URL, stats, "isolated")


class TableTests(unittest.TestCase):
    def test_fixed_workload(self):
        html = table.fixture(384)
        self.assertEqual(html.count("<article "), 384)
        self.assertEqual(html.count("#records.active .c"), 360)
        self.assertIn("if(n<18)requestAnimationFrame(tick)", html)
        self.assertNotIn("://", html)
        with self.assertRaises(ValueError):
            table.fixture(47)

    def test_two_full_passes_with_matching_signals(self):
        stats = profile("isolated")
        self.assertEqual(table.verify(384, [SIGNAL] * 2, OUTPUT, CHECKS, URL, stats, "isolated"), 163260)
        self.assertEqual(stats["timings"], [
            {"pass": 1, "load_ms": 59, "settle_ms": 3600, "elapsed_ms": 3659},
            {"pass": 2, "load_ms": 32, "settle_ms": 3600, "elapsed_ms": 3659},
        ])
        for signals in ([], [SIGNAL], [SIGNAL] * 3, [SIGNAL, SIGNAL + "1"],
                        ["completed-17-384-163260"] * 2, ["completed-18-383-163260"] * 2):
            with self.assertRaises(ValueError):
                table.verify(384, signals, OUTPUT, CHECKS, URL, stats, "isolated")
        for output in (OUTPUT.splitlines()[0], OUTPUT.replace("163260", "11", 1),
                       OUTPUT.replace("3463", "0"), OUTPUT.replace("true", "false")):
            with self.assertRaises(ValueError):
                table.verify(384, [SIGNAL] * 2, output, CHECKS, URL, stats, "isolated")
        with self.assertRaises(ValueError):
            table.verify(384, [SIGNAL] * 2, OUTPUT, CHECKS, URL, stats, "baseline")
        stats["samples"]["visits"][1]["cpu_samples"] = 0
        with self.assertRaises(ValueError):
            table.verify(384, [SIGNAL] * 2, OUTPUT, CHECKS, URL, stats, "isolated")

    def test_inadequate_memory_coverage_only_suppresses_the_affected_visit(self):
        runs = [{mode: profile(mode) for mode in ("isolated", "baseline")} for _ in range(2)]
        stats = runs[1]["isolated"]
        rows = [(40, i, None if i <= 4 else (8 << 20, 2 << 20)) for i in range(1, 9)]
        rows.append((10, 110, None))
        stats["samples"] = renderer_samples.report(rows, [(1, 4), (2, 8)], 0, 0)
        self.assertEqual(table.verify(384, [SIGNAL] * 2, OUTPUT, CHECKS, URL, stats, "isolated"), 163260)
        result = dict(rows=384, checksum=163260, screenshot_sha256="0" * 64, runs=runs)
        report = table.report(result)
        self.assertIn("首访私有提交采样峰 MiB | 不可比", report)
        self.assertIn("首访私有工作集采样峰 MiB | 不可比", report)
        self.assertIn("复访私有提交采样峰 MiB | 8.00 / 8.00", report)
        self.assertIn("首访 CPU ms | 50.00 / 50.00", report)
        self.assertIn("全程 Job 峰值提交 MiB | 10.00 / 10.00", report)
        self.assertIn("2 | 隔离 | 首访 | 0 | 4 | 200 | 200 | 200 | 不可比", report)
        self.assertIn("2 | 隔离 | 收尾 | 0 | 0 | 10 | 10 | 10 | 不可比", report)
        stats["samples"]["visits"][1]["peak_private_working_set_bytes"] = None
        report = table.report(result)
        self.assertIn("复访私有提交采样峰 MiB | 8.00 / 8.00", report)
        self.assertIn("复访私有工作集采样峰 MiB | 不可比", report)

    def test_each_visit_must_have_its_own_complete_window(self):
        first, second = OUTPUT.splitlines(keepends=True)
        for number, output, checks in [
            (1, first.replace("3659", "3658") + second, CHECKS),
            (2, first + second.replace("3659", "3631"), CHECKS),
            (2, OUTPUT, CHECKS.replace("load_ms=32", "load_ms=60")),
            (1, OUTPUT, CHECKS.replace("settle_ms=3600", "settle_ms=3599", 1)),
            (2, OUTPUT, CHECKS.replace("19 settle_ms=3600\n[check]", "19 settle_ms=3601\n[check]")),
        ]:
            with self.subTest(number=number, output=output, checks=checks):
                stats = profile("baseline")
                with self.assertRaisesRegex(ValueError, f"第 {number} 次访问未覆盖"):
                    table.verify(384, [SIGNAL] * 2, output, checks, URL, stats, "baseline")
                self.assertEqual(len(stats["timings"]), 2)

    def test_missing_duplicate_or_malformed_checks_are_not_evidence(self):
        for checks in ("", CHECKS.splitlines()[0], CHECKS + CHECKS,
                       CHECKS.replace("pass=2", "pass=1"), CHECKS.replace("pass=1", "pass=2"),
                       CHECKS.replace("load_ms=59", ""), CHECKS.replace("load_ms=32", "load_ms=-"),
                       CHECKS.replace("load_ms=32", "load_ms=32 load_ms=0"),
                       CHECKS.replace("settle_ms=3600", "", 1)):
            with self.subTest(checks=checks), self.assertRaises(ValueError):
                table.verify(384, [SIGNAL] * 2, OUTPUT, checks, URL, profile("baseline"), "baseline")

    def test_isolated_baseline_preserves_version_identity_and_order(self):
        with TemporaryDirectory() as directory:
            root = Path(directory)
            variants = {key: root / key for key in ("baseline", "isolated")}
            for path in variants.values():
                path.write_bytes(path.name.encode())
            order = []

            def measure(folder, exe, mode, rows, html, record, scenario):
                order.append(exe.name)
                record.update(profile("isolated"), screenshot_sha256="0" * 64)
                record["checksum"] = table.verify(rows, [SIGNAL] * 2, OUTPUT, CHECKS, URL, record, mode)

            dest = root / "table"
            with patch.object(table, "measure", side_effect=measure), patch("builtins.print"):
                table.compare(dest, variants, 384, 2, baseline_renderer_process=True)
            self.assertEqual(order, ["baseline", "isolated", "isolated", "baseline"])
            summary = json.loads((dest / "summary.json").read_bytes())
            self.assertIs(summary["baseline_renderer_process"], True)
            self.assertIn("两版均启用独立渲染进程", (dest / "report.md").read_text(encoding="utf-8"))

    def test_alternating_pairs_and_failure_evidence(self):
        for mismatch in (None, "checksum", "screenshot_sha256", "观察窗口"):
            with self.subTest(mismatch=mismatch), TemporaryDirectory() as directory:
                root = Path(directory)
                variants = {key: root / key for key in ("baseline", "isolated")}
                for path in variants.values():
                    path.write_bytes(path.name.encode())
                order = []

                def measure(folder, exe, mode, rows, html, record, scenario):
                    self.assertEqual(scenario, "table")
                    order.append(mode)
                    record.update(profile(mode), checksum=163260, screenshot_sha256="0" * 64)
                    if mismatch and len(order) == 3:
                        if mismatch == "观察窗口":
                            table.verify(rows, [SIGNAL] * 2, OUTPUT, CHECKS.replace("load_ms=32", "load_ms=60"),
                                         URL, record, mode)
                        record[mismatch] = 1 if mismatch == "checksum" else "1" * 64

                dest = root / "table"
                with patch.object(table, "measure", side_effect=measure), patch("builtins.print"):
                    if mismatch:
                        with self.assertRaisesRegex(ValueError, mismatch):
                            table.compare(dest, variants, 384, 2)
                        self.assertFalse((dest / "report.md").exists())
                    else:
                        table.compare(dest, variants, 384, 2)
                        self.assertEqual(order, ["baseline", "isolated", "isolated", "baseline"])
                        report = (dest / "report.md").read_text(encoding="utf-8")
                        self.assertIn("全程 Job CPU ms | 110.00 / 110.00", report)
                        self.assertIn("全程 Job 内核态 CPU ms | 20.00 / 20.00", report)
                        self.assertIn("复访私有工作集采样峰 MiB | 2.00 / 2.00", report)
                        self.assertIn("截图及退出 CPU ms | 10.00 / 10.00", report)
                        self.assertIn("首访用户态 CPU ms | 40.00 / 40.00", report)
                        self.assertIn("复访内核态 CPU ms | 10.00 / 10.00", report)
                        self.assertIn("截图及退出内核态 CPU ms | 0.00 / 0.00", report)
                    with self.assertRaises(FileExistsError):
                        table.compare(dest, variants, 384, 2)
                summary = json.loads((dest / "summary.json").read_bytes())
                self.assertEqual(summary["status"], "incomplete" if mismatch else "complete")
                self.assertEqual(summary["fixture_sha256"], table.digest(dest / "fixture.html"))
                self.assertEqual(len(summary["runs"]), 2)
                if mismatch == "观察窗口":
                    self.assertEqual(summary["runs"][1]["isolated"]["timings"][1]["load_ms"], 60)


class GithubInlineTests(unittest.TestCase):
    def test_missing_or_untrusted_input_never_reaches_server(self):
        with TemporaryDirectory() as directory, patch.object(table, "ThreadingHTTPServer") as server:
            root = Path(directory)
            with patch.object(table, "DATA", root):
                with self.assertRaises(FileNotFoundError):
                    table.compare(root / "result", {}, 384, 2, "github-inline")
                path = root / "fixtures" / "github-home-v1.html.txt"
                path.parent.mkdir()
                path.write_bytes(b'<script src="https://untrusted.invalid/"></script>')
                with self.assertRaisesRegex(ValueError, "清理"):
                    table.compare(root / "result", {}, 384, 2, "github-inline")
                self.assertFalse((root / "result").exists())
                server.assert_not_called()

    def test_textures_require_verified_pixels_on_both_visits(self):
        stats = dict(profile("isolated"), requests=2, served=2)
        title = "textures verified"
        out = GITHUB_OUTPUT.replace('"127.0.0.1"', f'"{title}"')
        self.assertEqual(table.verify_static(out, CHECKS, URL, stats, "isolated", title), 6671)
        for bad in (out.replace(title, "textures failed", 1), out.replace(title, "pending"),
                    out.replace("6671", "0", 1)):
            with self.assertRaises(ValueError):
                table.verify_static(bad, CHECKS, URL, stats, "isolated", title)

    def test_two_visits_require_matching_paint_and_complete_windows(self):
        stats = dict(profile("isolated"), requests=2, served=2)
        self.assertEqual(table.verify_github(GITHUB_OUTPUT, CHECKS, URL, stats, "isolated"), 6671)
        for output in (GITHUB_OUTPUT.splitlines()[0], GITHUB_OUTPUT.replace("6671", "3", 1),
                       GITHUB_OUTPUT.replace("6671", "0"), GITHUB_OUTPUT.replace("true", "false"),
                       GITHUB_OUTPUT.replace(URL, URL + "2", 1),
                       GITHUB_OUTPUT.replace("final_url=" + URL, "final_url=" + URL + "2"),
                       GITHUB_OUTPUT.replace("3659", "3658", 1)):
            with self.subTest(output=output), self.assertRaises(ValueError):
                table.verify_github(output, CHECKS, URL, stats, "isolated")
        for requests, served in [(1, 1), (3, 2), (2, 1)]:
            with self.assertRaises(ValueError):
                table.verify_github(GITHUB_OUTPUT, CHECKS, URL,
                                    dict(stats, requests=requests, served=served), "isolated")

    def test_local_replay_accepts_only_unmodified_sanitized_markup(self):
        with TemporaryDirectory() as directory:
            fixture = Path(directory) / "fragment"
            prefix = b"<style>.card{color:#222}</style>"
            for unsafe in (b"<script>alert(1)</script>", b'<img src="/x">',
                           b'<link rel="stylesheet" href="https://github.githubassets.com/assets/a.css">',
                           b'<style>p{background:url(/x)}</style>', b'<div onload="x"></div>'):
                with self.subTest(unsafe=unsafe):
                    fixture.write_bytes(prefix + unsafe)
                    with self.assertRaises(ValueError):
                        table.github_fixture.read_inline(fixture)
            data = prefix + b'<a href="#">x &amp; y</a>'
            fixture.write_bytes(data)
            self.assertEqual(table.github_fixture.read_inline(fixture), data)

    def test_original_bytes_only_for_first_two_page_requests(self):
        site = Mock(prefix="/example/", fixture=b"TAB\r\n\xe4\xb8\xad", requests=0, served=0,
                    lock=table.threading.Lock())
        for path, expected in [("1", site.fixture), ("1", site.fixture), ("1", b""), ("other", b"")]:
            request = Mock(server=site, path=site.prefix + path, wfile=io.BytesIO())
            table.GithubSite.do_GET(request)
            self.assertEqual(request.wfile.getvalue(), expected)
            if expected:
                request.send_header.assert_any_call("Cache-Control", "no-store")
                request.send_header.assert_any_call("Content-Length", str(len(expected)))
            else:
                request.send_error.assert_called_once_with(404)
        self.assertEqual((site.requests, site.served), (4, 2))

    def test_offline_measurement_summary_and_cross_round_checks(self):
        data = b"<style>body{color:red}</style><b>test TAB</b>\r\n"
        sha = hashlib.sha256(data).hexdigest()
        for mismatch in (None, "paint_items", "screenshot_sha256"):
            with self.subTest(mismatch=mismatch), TemporaryDirectory() as directory:
                root = Path(directory)
                path = root / "fixtures" / "github-home-v1.html.txt"
                path.parent.mkdir()
                path.write_bytes(data)
                variants = {mode: root / mode for mode in ("baseline", "isolated")}
                for exe in variants.values():
                    exe.write_bytes(exe.name.encode())
                dest = root / "result"
                order = []

                def execute(folder, name, cmd, process_stats, samples):
                    mode = Path(cmd[0]).name
                    order.append(mode)
                    self.assertEqual(name, "github-inline")
                    self.assertEqual(cmd[cmd.index("--settle-ms") + 1], "3600")
                    self.assertIn("--repeat-once", cmd)
                    self.assertTrue(samples)
                    self.assertEqual(site.fixture, data)
                    site.requests = site.served = 2
                    process_stats.update(profile(mode))
                    change = mismatch if len(order) == 3 else None
                    png = (b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR\0\0\x05\0\0\0\x03\x20"
                           + (b"x" if change == "screenshot_sha256" else b"")
                           + b"\0\0\0\0IEND\xaeB\x60\x82")
                    (folder / "final.png").write_bytes(png)
                    output = GITHUB_OUTPUT.replace(URL, cmd[cmd.index("--check") + 1])
                    return (output.replace("6671", "3") if change == "paint_items" else output), CHECKS

                with (patch.object(table, "DATA", root),
                      patch.object(table, "ThreadingHTTPServer") as server,
                      patch.object(table.threading, "Thread"), patch.object(table, "execute", execute),
                      patch("builtins.print")):
                    site = server.return_value.__enter__.return_value
                    site.server_port = 1234
                    if mismatch:
                        with self.assertRaisesRegex(ValueError, mismatch):
                            table.compare(dest, variants, 0, 2, "github-inline")
                        self.assertFalse((dest / "report.md").exists())
                    else:
                        table.compare(dest, variants, 0, 2, "github-inline")
                        self.assertEqual(order, ["baseline", "isolated", "isolated", "baseline"])
                        report = (dest / "report.md").read_text(encoding="utf-8")
                        self.assertIn(sha, report)
                        self.assertIn("6671", report)
                        self.assertNotIn(site.prefix, report)
                    server.assert_called_with(("127.0.0.1", 0), table.GithubSite)
                summary = json.loads((dest / "summary.json").read_bytes())
                self.assertEqual(summary["fixture_sha256"], sha)
                self.assertEqual(summary["status"], "incomplete" if mismatch else "complete")
                self.assertNotIn(site.prefix, json.dumps(summary))
                self.assertEqual(summary["runs"][0]["baseline"]["requests"], 2)
                self.assertEqual(path.read_bytes(), data)


if __name__ == "__main__":
    unittest.main()
