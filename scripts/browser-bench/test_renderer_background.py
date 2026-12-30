"""测试窗口置底只影响本次宿主，并在重显时重新执行。"""

from ctypes import wintypes as wt
import ctypes as ct
import os
import time
import unittest
from unittest.mock import Mock

from renderer_background import BOTTOM, CREATE, NO_ACTIVATE, SHOW, background_windows, place


class BackgroundWindowsTest(unittest.TestCase):
    def setUp(self):
        self.api = Mock()

        def owner(hwnd, pid):
            ct.cast(pid, ct.POINTER(wt.DWORD))[0] = 42

        self.api.GetWindowThreadProcessId.side_effect = owner
        self.api.GetAncestor.return_value = 18
        self.api.GetWindowLongW.return_value = 0x00040000

    def test_only_target_top_level_window(self):
        for args in [(0, SHOW), (18, 0x8001), (18, SHOW, -4), (18, SHOW, 0, 1), (19, CREATE)]:
            place(self.api, 42, *args)
        place(self.api, 777, 18, SHOW)
        self.api.SetWindowPos.assert_not_called()
        self.api.SetWindowLongW.assert_not_called()

    def test_create_and_reshow_preserve_app_style_and_geometry(self):
        place(self.api, 42, 18, CREATE)
        self.api.SetWindowLongW.assert_called_once_with(18, -20, 0x00040000 | NO_ACTIVATE)
        self.api.GetWindowLongW.return_value |= NO_ACTIVATE
        place(self.api, 42, 18, SHOW)
        self.assertEqual(self.api.SetWindowLongW.call_count, 1)
        self.assertEqual(self.api.SetWindowPos.call_count, 2)
        self.api.SetWindowPos.assert_called_with(18, BOTTOM, 0, 0, 0, 0, 0x4013)

    @unittest.skipUnless(os.name == "nt", "Windows 原生事件")
    def test_hidden_window_is_marked_before_show_without_activation(self):
        user = ct.WinDLL("user32", use_last_error=True)
        user.CreateWindowExW.restype = wt.HWND
        user.CreateWindowExW.argtypes = (wt.DWORD, wt.LPCWSTR, wt.LPCWSTR, wt.DWORD,
                                         ct.c_int, ct.c_int, ct.c_int, ct.c_int,
                                         wt.HWND, wt.HANDLE, wt.HANDLE, ct.c_void_p)
        user.GetWindowLongW.argtypes = (wt.HWND, ct.c_int)
        user.DestroyWindow.argtypes = (wt.HWND,)
        with background_windows(os.getpid()):
            # 自带的静态控件类，不传 WS_VISIBLE。全程不显示，也不向其他窗口发消息。
            hwnd = user.CreateWindowExW(0, "STATIC", "Verve bench", 0, 0, 0, 8, 8, None, None, None, None)
            self.assertTrue(hwnd)
            try:
                deadline = time.monotonic() + 2
                while not user.GetWindowLongW(hwnd, -20) & NO_ACTIVATE and time.monotonic() < deadline:
                    # 接收 Win32 在跨线程修改样式时发送的 WM_STYLECHANGING 等消息。
                    msg = wt.MSG()
                    user.PeekMessageW(ct.byref(msg), None, 0, 0, 0)
                    time.sleep(0.01)
                self.assertTrue(user.GetWindowLongW(hwnd, -20) & NO_ACTIVATE)
                self.assertFalse(user.GetWindowLongW(hwnd, -16) & 0x10000000)
            finally:
                user.DestroyWindow(hwnd)
