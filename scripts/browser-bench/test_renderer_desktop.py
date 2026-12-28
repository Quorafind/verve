"""脱离窗口和控制文件测试 GPUI 桌面复测的身份、回收和计数逻辑。"""

from contextlib import ExitStack
import json
from pathlib import Path
import unittest
from unittest.mock import Mock, patch

import renderer_desktop as desktop
from renderer_process import ProcessTimes


REPORT = """tabs=2 active=1 priv_commit=42MB
 [0] id=91 state=discarded url=private title="sensitive"
*[1] id=74 state=live      url=private title="test"
"""


def frame(label, generation=2):
    return dict(tab_id=91, generation=generation, viewport=[904, 750], scale=1.25, elements=[
        dict(tag="button", label=label, node=3, window_click=None),
        dict(tag="button", label=label, node=8, window_click=[12.75, 90]),
    ])


class DesktopTests(unittest.TestCase):
    def test_tab_scope_and_discarded_state(self):
        ids, active, states = desktop.parse_tabs(REPORT)
        self.assertEqual((ids, active, states), ([91, 74], 74, {91: "discarded", 74: "live"}))
        self.assertEqual(desktop.discarded_tabs(states), {91})
        frozen = desktop.parse_tabs(REPORT.replace("discarded", "frozen"))[2]
        self.assertEqual(frozen[91], "frozen")
        self.assertFalse(desktop.discarded_tabs(frozen))
        for malformed in ("", REPORT.replace("74", "91"), REPORT.replace("active=1", "active=0"),
                          REPORT.replace("tabs=2", "tabs=3"), REPORT.replace("live", "private"), REPORT + REPORT):
            with self.assertRaises(ValueError) as failure:
                desktop.parse_tabs(malformed)
            self.assertNotIn("private", str(failure.exception))

    def setUp(self):
        self.process = Mock(pid=11, handle=100, started=desktop.perf_counter())
        self.process.poll.return_value = None
        self.ctl = desktop.Control(self.process, Path("cli"), Mock())
        self.ctl.path.exists.return_value = True

    def test_click_reobserves_original_generation_and_preserves_point(self):
        self.ctl.command = Mock(side_effect=[
            json.dumps(frame("Page1-1")), "OK", json.dumps(frame("Page1-2")),
        ])
        self.ctl.click(1, 1, (91, 2))
        self.assertEqual(self.ctl.observations[1], [dict(viewport=[904, 750], scale=1.25)] * 2)
        self.assertEqual(self.ctl.command.call_args_list[1].args, ("click-at", 91, 2, 8, 12.75, 90))
        self.assertEqual(self.ctl.command.call_args_list[2].args, ("elements",))
        self.ctl.command = Mock(return_value=json.dumps(frame("Page1-1", generation=3)))
        with self.assertRaises(ValueError):
            self.ctl.click(1, 1, (91, 2))
        self.ctl.command.assert_called_once_with("elements", observe=True)

    def test_viewport_and_scale_must_be_finite_and_positive(self):
        for bad in (dict(scale=True), dict(scale=float("nan")), dict(scale=None), dict(scale=-1),
                    dict(viewport=[800]), dict(viewport=[1, 0]), dict(viewport=[1, "800"])):
            with self.subTest(bad=bad), self.assertRaises(desktop.ValidationError):
                desktop.geometry(dict(frame("Page1-1"), **bad))

    def test_resize_during_button_update_preserves_observations_and_stops(self):
        for change in (dict(scale=2), dict(viewport=[910, 720])):
            self.ctl.observations.clear()
            old = frame("Page1-0")
            self.ctl.command = Mock(side_effect=[json.dumps(old), "OK", json.dumps(dict(old, **change))])
            with self.assertRaisesRegex(desktop.ValidationError, "同一页面"):
                self.ctl.click(1, 0, (91, 2))
            self.assertEqual(len(self.ctl.observations[1]), 2)
            self.assertNotEqual(*self.ctl.observations[1])
            self.assertEqual(self.ctl.command.call_count, 3)

    def test_report_rejects_viewport_or_scale_mismatch(self):
        for change in (dict(scale=2), dict(viewport=[910, 720])):
            first = desktop.geometry(frame("Page1-1"))
            a = dict(documents=[dict(observations=[first])])
            b = dict(documents=[dict(observations=[first, first])])
            pair = dict(isolated=a, baseline=b)
            self.assertEqual(desktop.check_geometry(1, [pair]), [first])
            b["documents"][0]["observations"] = [dict(first, **change)]
            with self.assertRaisesRegex(desktop.ValidationError, "不能比较"):
                desktop.report(dict(normal_close=True, runs={1: [pair]}))
            with self.assertRaisesRegex(desktop.ValidationError, "不能比较"):
                desktop.check_geometry(1, [dict(isolated=a), dict(isolated=b)])

    def test_controller_does_not_retry_uncertain_click_or_echo_output(self):
        self.ctl.command = Mock(side_effect=[json.dumps(frame("Page1-1")), TimeoutError()])
        with self.assertRaises(TimeoutError):
            self.ctl.click(1, 1, (91, 2))
        self.assertEqual(self.ctl.command.call_count, 2)
        with patch.object(desktop.subprocess, "run", return_value=Mock(returncode=1, stdout=b"private")):
            ctl = desktop.Control(self.process, Path("cli"), Path("test"))
            with self.assertRaises(ValueError) as failure:
                ctl.command("select", 0)
            self.assertNotIn("private", str(failure.exception))
            self.assertIsNone(ctl.command("elements", observe=True))

    def test_read_only_timeout_record_has_no_argument_or_response(self):
        error = desktop.subprocess.TimeoutExpired("private", 8, output=b"private")
        with patch.object(desktop.subprocess, "run", side_effect=error):
            self.assertIsNone(self.ctl.command("elements", observe=True))
            with self.assertRaises(desktop.subprocess.TimeoutExpired):
                self.ctl.command("open", "private")
        self.assertNotIn("private", str(self.ctl.timings))
        self.assertEqual([e["status"] for e in self.ctl.timings], ["timeout", "timeout"])
        self.assertTrue(all(e["elapsed_ms"] >= 0 for e in self.ctl.timings))

    def test_foreign_or_stale_handle_rejected(self):
        win = Mock()
        win.children.return_value = {12}
        win.identity.return_value = 3
        win.process_times.side_effect = lambda h: ProcessTimes(h, 0, 0)

        def verify(member=True, handle=101):
            return desktop.verify_target(win, self.process, Path("local"), {11: 100, 12: handle},
                                         (42, 3), 12, lambda _: member)

        self.assertEqual(verify(), 101)
        with self.assertRaises(ValueError):
            verify(member=False)
        with self.assertRaises(ValueError):
            verify(handle=98)
        win.identity.return_value = 4
        with self.assertRaises(ValueError):
            verify()
        win.identity.return_value = 3
        win.children.return_value = {12, 19}
        with self.assertRaises(ValueError):
            verify()
        win.terminate.assert_not_called()

    def test_four_pages_with_retired_first_page(self):
        for isolated in (True, False):
            with self.subTest(isolated=isolated):
                self.scenario(isolated)

    def test_normal_close_uses_controller_for_both_modes(self):
        for isolated in (True, False):
            with self.subTest(isolated=isolated):
                self.scenario(isolated, normal_close=True)

    def test_gpu_usage_keeps_shared_memory_per_process_and_unknowns_missing(self):
        values = {41: {"shared_bytes": 1024}, 42: {"shared_bytes": None}}
        reader = Mock(return_value=values)
        stats = desktop.gpu_reading(reader, 41, {41: 1, 42: 2})
        reader.assert_called_once_with({41, 42})
        self.assertEqual(stats["host"]["shared_bytes"], 1024)
        self.assertIsNone(stats["processes"][42]["shared_bytes"])
        self.assertNotIn("shared_bytes", stats)
        with self.assertRaises(desktop.ValidationError):
            desktop.gpu_reading(reader, 41, {41: 1})

    def test_report_pairs_medians_and_explains_failure_path(self):
        def row(cpu):
            return dict(job=dict(cpu_ms=cpu, peak_commit_bytes=16 * 2**20),
                        documents=[dict(observations=[desktop.geometry(frame(""))]) for _ in range(2)],
                        retired_pages=dict(idle_end=[], after_close=[]))

        result = dict(normal_close=True, runs={"2": [
            dict(baseline=row(120), isolated=row(150)), dict(baseline=row(150), isolated=row(170)),
            dict(baseline=row(50), isolated=row(60))]})
        report = desktop.report(result)
        self.assertIn("| 全程 Job CPU | 150.00 / 120.00 | 115.00 / 100.00 | 150.00 | 120.00 | 20.00 |", report)
        self.assertIn("关页后私有工作集", report)
        self.assertIn("904×750 @ 1.25", report)
        self.assertIn("关页前校验 CPU", report)
        self.assertIn("退出前校验 CPU", report)
        self.assertIn("正常关闭", report)
        self.assertNotIn("映像去重驻留合计", report)
        result["image_stats"] = True
        for pair in result["runs"]["2"]:
            for mode, mib in [("baseline", 33), ("isolated", 35)]:
                pair[mode]["idle"] = dict(images=dict(total=dict(union_bytes=mib * 2**20)))
        report = desktop.report(result)
        self.assertIn("| 静置映像去重驻留合计 | 35.00 / 33.00 | 35.00 / 33.00 | 35.00 | 33.00 | 2.00 |", report)
        self.assertIn("| 关页后映像去重驻留合计 | – / – |", report)
        result["normal_close"] = False
        self.assertIn("强制结束", desktop.report(result))
        result["runs"]["2"][1]["baseline"]["retired_pages"]["after_close"] = [1]
        report = desktop.report(result)
        self.assertIn("存活页面不同", report)
        self.assertIn("| 150.00 | 120.00 | – |", report)

    def test_long_idle_waits_for_reclamation_and_rechecks_after_close(self):
        for isolated in (True, False):
            self.scenario(isolated, normal_close=True, long_idle=True)

    def test_normal_close_rejects_lingering_renderer(self):
        with self.assertRaisesRegex(desktop.ValidationError, "目标渲染进程未退出"):
            self.scenario(True, normal_close=True, lingering=True)

    def test_workload_reaches_its_final_state_before_normal_close(self):
        for isolated in (True, False):
            with self.subTest(isolated=isolated):
                self.scenario(isolated, normal_close=True, animate=True)

    def test_fixture_fingerprint_includes_each_document_and_its_images(self):
        template, images = desktop.input_data("button", 4)
        self.assertEqual(template.replace("TAB", "2").encode(), desktop.page(2))
        old = desktop.fixture_hash(template, images, 4)
        self.assertNotEqual(old, desktop.fixture_hash(template, images, 2))
        self.assertNotEqual(old, desktop.fixture_hash(template, {"x": b"png"}, 4))

    def scenario(self, isolated, *, normal_close=False, lingering=False, animate=False, long_idle=False):
        win, ctl, proc = Mock(), Mock(), self.process
        tabs, pids = [], set()
        retired = set()
        ctl.observations = {i: [desktop.geometry(frame(""))] for i in range(1, 5)}
        ctl.timings = []
        proc.stats.side_effect = lambda: dict(active=int(bool(tabs)) + len(pids), cpu_ms=proc.stats.call_count,
                                               user_ms=proc.stats.call_count * 0.75,
                                               kernel_ms=proc.stats.call_count * 0.25,
                                               elapsed_ms=150, process_count=5 if isolated else 1)
        proc.wait.return_value = 0
        win.children.side_effect = lambda *_: pids.copy()
        win.open.side_effect = lambda access, _, pid: pid + 200
        win.wait.side_effect = lambda handle, _: 258 if handle - 200 in pids else 0
        win.process_times.return_value = ProcessTimes(10, 2, 4)
        win.identity.return_value = 3
        win.sample.return_value = {}
        ctl.remaining.return_value = 95 if long_idle else 42
        def snapshot():
            statuses = {t: "discarded" if t in retired else "frozen" for t in tabs}
            statuses[tabs[-1]] = "live"
            return tabs.copy(), tabs[-1], statuses

        ctl.tabs.side_effect = snapshot
        ctl.wait_for.side_effect = lambda probe, _: self.assertTrue(probe())

        def observe(index, count, identity=None):
            if count:
                self.assertEqual(identity, (20 + index, 3))
            if not count:
                tabs.append(20 + index)
                if isolated:
                    pids.add(30 + index)
            return 20 + index, 3, 10, 50, 50

        def settle(_):
            retired.add(21)
            pids.discard(31)

        def terminate(handle, _):
            self.assertEqual(handle, 234)
            tabs.pop()
            pids.remove(34)
            return True

        def command(cmd, *_):
            if cmd == "close":
                tabs.pop()
                if not lingering:
                    pids.discard(34)
            if cmd == "quit":
                tabs.clear()
                pids.clear()

        def member(handle, job, result):
            result._obj.value = True
            return True

        ctl.observe.side_effect = observe
        ctl.command.side_effect = command
        win.terminate.side_effect = terminate
        row = {}
        with ExitStack() as stack:
            stack.enter_context(patch.object(desktop.ct, "WinDLL", create=True))
            stack.enter_context(patch.object(desktop, "api", return_value=member))
            stack.enter_context(patch.object(desktop, "sleep", side_effect=settle))
            animation = stack.enter_context(patch.object(desktop, "animation"))
            animation.return_value = {"signal": "done-120-544px"}
            desktop.measure(stack, win, proc, ctl, Path("local"), list(range(4)), isolated, row,
                            normal_close=normal_close, site=Mock() if animate else None, long_idle=long_idle)
            self.assertEqual(animation.call_count, int(animate))
            ctl.observe.assert_called_with(4, 3 if animate else 2, (24, 3))
        self.assertEqual(row["surviving_tabs"], [21, 22, 23])
        self.assertEqual(row["retired_tabs"], [21])
        states = dict(idle_start=[1], idle_end=[1], survivor=[1], after_close=[1])
        if long_idle:
            states["reclaimed"] = [1]
            self.assertIn("reclaimed", row)
            self.assertEqual(win.sample.call_args_list[0].args[1], desktop.LONG_IDLE)
            self.assertEqual(win.sample.call_args.args[1], desktop.RECLAIM)
        self.assertEqual(row["retired_pages"], states)
        self.assertEqual(row["page_states"]["idle_end"], ["discarded", "frozen", "frozen", "live"])
        self.assertEqual(row["page_states"]["after_close"], ["discarded", "frozen", "live"])
        self.assertEqual(row["survivor_tab"], 23)
        ctl.click.assert_called_with(3, 1, (23, 3))
        forced = isolated and not normal_close
        self.assertEqual(win.terminate.call_count, int(forced))
        self.assertEqual(row["close_method"], "terminate_renderer" if forced else "cli_close")
        self.assertEqual(row["job"]["active"], 0)
        for action in ("close_page", "exit"):
            before = row["close_validation" if action == "close_page" else "exit_validation"]
            self.assertEqual(row[action]["cpu_ms"], row[action]["job"]["cpu_ms"] - before["job"]["cpu_ms"])
            self.assertEqual(before["cpu_ms"], 1)
            self.assertEqual((before["user_ms"], before["kernel_ms"]), (0.75, 0.25))
        if isolated:
            self.assertEqual(row["documents"][0]["retired_cpu_ms"], 6)
            self.assertEqual(row["documents"][-1]["closed_cpu_ms"], 6)
            self.assertEqual(win.sample.call_args.args[2], 12)
            self.assertEqual([call.args[0] for call in win.open.call_args_list],
                             [0x100400] * 3 + [0x100400 | int(forced)])
            win.wait.assert_any_call(234, 3000)
        if not forced:
            ctl.command.assert_any_call("close", 3)


if __name__ == "__main__":
    unittest.main()
