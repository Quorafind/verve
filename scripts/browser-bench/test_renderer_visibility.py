import unittest
from unittest.mock import Mock, patch

import renderer_visibility as visibility
from renderer_windows import check_stage


def cycle(colors):
    rows = {phase: dict(pids=[8, 11, 12], host=2**20, private=4 * 2**20, working=None)
            for phase in visibility.STAGES}
    output = bytearray()
    with patch.object(visibility, "client_color", side_effect=colors) as probe:
        for phase in visibility.STAGES:
            output.extend(f"VERVE_HANDLE {phase} window:112:1\r\n".encode())
            visibility.observe(phase, rows, output)
            if phase in visibility.CAPTURES:
                output.extend(f"VERVE_CAPTURE {phase} {visibility.CAPTURES[phase]}\r\n".encode())
            if phase == "updated":
                output.extend(b"VERVE_CAPTURE background #d04e24\r\n")
        probe.assert_called_with(112, 8)
    return rows


class VisibilityTests(unittest.TestCase):
    def test_window_must_retain_process_across_hide_and_show(self):
        check_stage("unchanged", [8, 11, 12], 8, [8, 11, 12], True, visibility.STAGES)
        check_stage("closed", [8, 11], 8, [8, 11, 12], True, visibility.STAGES)
        with self.assertRaises(ValueError):
            check_stage("restored", [8, 11, 14], 8, [8, 11, 12], True, visibility.STAGES)

    def test_rejects_stale_client_pixels_and_missing_captures(self):
        with self.assertRaisesRegex(ValueError, "restored"):
            cycle([visibility.BEFORE] * 3)
        with self.assertRaisesRegex(ValueError, "unchanged"):
            cycle([visibility.BEFORE, "#000000", visibility.AFTER])
        with self.assertRaisesRegex(ValueError, "截图"):
            visibility.observe("closed", {}, b"VERVE_CAPTURE shown #2460c0\n")

    def test_hidden_waits_for_new_frame_unless_background_rendering_is_enabled(self):
        log = (b"VERVE_CAPTURE shown #2460c0\nVERVE_CAPTURE unchanged #2460c0\n"
               b"VERVE_CAPTURE updated #2460c0\nVERVE_CAPTURE background #d04e24\n"
               b"VERVE_CAPTURE restored #d04e24\n")
        visibility.observe("closed", {}, log)
        for phase, expected, stale in ((b"updated", b"#2460c0", b"#d04e24"),
                                       (b"background", b"#d04e24", b"#2460c0"),
                                       (b"restored", b"#d04e24", b"#2460c0")):
            with self.subTest(phase=phase), self.assertRaises(ValueError):
                visibility.observe("closed", {}, log.replace(phase + b" " + expected, phase + b" " + stale))

    def test_unreadable_client_area_is_not_counted_as_verified(self):
        rows = cycle([visibility.BEFORE, "#2461bf", visibility.AFTER])
        for colors in [[None] * 3, ["#000000"] * 3, [visibility.BEFORE, None, visibility.AFTER]]:
            with self.subTest(colors=colors):
                report = visibility.report([dict(baseline=rows, isolated=cycle(colors))])
                self.assertIn("完整覆盖 1/2", report)
                self.assertIn("改色恢复 | 整树私有工作集 | – | – | – |", report)

    def test_reads_only_owned_and_uncovered_window(self):
        def fake_owner(hwnd, pid):
            pid._obj.value = 8
            return 1

        def fake_rect(hwnd, bounds):
            bounds._obj.right = 300
            bounds._obj.bottom = 200
            return 1

        methods = dict(GetWindowThreadProcessId=fake_owner, IsWindowVisible=lambda h: 1,
                       GetClientRect=fake_rect, ClientToScreen=lambda h, p: 1,
                       WindowFromPoint=Mock(return_value=44), GetDC=Mock(return_value=7),
                       GetPixel=Mock(return_value=0xC06024), ReleaseDC=Mock())
        with patch.object(visibility.ct, "WinDLL", create=True), \
                patch.object(visibility, "api", side_effect=lambda dll, name, *args: methods[name]):
            self.assertIsNone(visibility.client_color(44, 3))
            self.assertIsNone(visibility.client_color(33, 8))
            methods["GetDC"].assert_not_called()
            methods["GetPixel"].assert_not_called()
            self.assertEqual(visibility.client_color(44, 8), visibility.BEFORE)
            methods["GetPixel"].assert_called_once_with(7, 150, 100)
            methods["ReleaseDC"].assert_called_once_with(44, 7)


if __name__ == "__main__":
    unittest.main()
