"""只在本 Python 进程中临时命名一个测试线程，无需浏览器。"""

import ctypes as ct
from ctypes import wintypes as wt
import os
import sys
import threading
import unittest
from unittest.mock import Mock, call, patch

import renderer_threads as threads


class ThreadTests(unittest.TestCase):
    def setUp(self):
        self.win = threads.Threads.__new__(threads.Threads)
        self.win.open = Mock(return_value=70)
        self.win.owner = Mock(return_value=17)
        self.win.free = Mock()
        self.win.close = Mock()
        self.win.exit_code = Mock(side_effect=lambda h, p: self.write(p, 259))

        def times(handle, created, exited, kernel, user):
            self.write(kernel, 12345)
            self.write(user, 98765)
            return True

        self.win.times = Mock(side_effect=times)
        self.name("browser-tab-17-g3")

    @staticmethod
    def write(pointer, value):
        pointer._obj.value = value
        return True

    def name(self, name):
        buf = ct.create_unicode_buffer(name)

        def describe(handle, pointer):
            self.write(pointer, ct.addressof(buf))
            return 0

        self.win.description = Mock(side_effect=describe)

    def test_only_target_pids_opened_and_result_sorted(self):
        self.win.snapshot = Mock(return_value=20)
        rows = iter([(18, 10), (17, 11), (17, 12)])

        def advance(snapshot, pointer):
            if pair := next(rows, None):
                pointer._obj.pid, pointer._obj.tid = pair
                self.name("browser-tab-11-g1" if pair[1] == 11 else "browser-tab-2-g3")
                return True
            return False

        self.win.first = self.win.next = advance
        with patch.object(threads, "Threads", return_value=self.win), \
                patch.object(ct, "get_last_error", create=True, return_value=18):
            found = threads.documents({17})
        self.assertEqual(self.win.open.call_args_list, [call(0x800, False, 11), call(0x800, False, 12)])
        self.assertEqual(found[0], dict(pid=17, tid=12, tab=2, generation=3,
                                        user_ms=9.8765, kernel_ms=1.2345))
        self.assertEqual([row["tab"] for row in found], [2, 11])
        self.win.close.assert_has_calls([call(70), call(70), call(20)])
        self.assertEqual(self.win.free.call_count, 2)

    def test_reused_id_and_already_gone(self):
        self.win.owner.return_value = 18
        self.assertIsNone(self.win.document(17, 11))
        self.win.description.assert_not_called()
        self.win.times.assert_not_called()
        self.win.close.assert_called_once_with(70)
        self.win.open.return_value = 0
        with patch.object(ct, "get_last_error", create=True, return_value=87):
            self.assertIsNone(self.win.document(17, 11))

    def test_no_partial_matches_no_leaked_names(self):
        invalid = ["", "browser-tab-9-g0", "browser-tab-03-g2", "browser-tab-3-g2-extra",
                   "other-browser-tab-3-g2", "browser-tab-3-g2\n"]
        for name in invalid:
            self.name(name)
            self.assertIsNone(self.win.document(17, 11))
        self.win.times.assert_not_called()
        self.assertEqual(self.win.close.call_count, len(invalid))
        self.assertEqual(self.win.free.call_count, len(invalid))

    def test_thread_exit_or_description_error(self):
        self.win.exit_code.side_effect = lambda h, p: self.write(p, 0)
        self.assertIsNone(self.win.document(17, 11))
        self.win.description = Mock(return_value=-1)
        self.assertIsNone(self.win.document(17, 11))
        self.win.exit_code.side_effect = lambda h, p: self.write(p, 259)
        with self.assertRaisesRegex(OSError, "HRESULT"):
            self.win.document(17, 11)
        self.assertEqual(self.win.close.call_count, 3)

    def test_bad_or_empty_scope_does_not_open_any_handle(self):
        with patch.object(threads, "Threads") as win:
            self.assertEqual(threads.documents(set()), [])
            for pid in (0, -1, 2**32, True, "200"):
                with self.assertRaises(ValueError):
                    threads.documents({pid})
            win.assert_not_called()

    @unittest.skipUnless(sys.platform == "win32", "需要 Windows")
    def test_native_thread_in_this_process(self):
        dll = ct.WinDLL("kernel32", use_last_error=True)
        if not hasattr(dll, "SetThreadDescription") or not hasattr(dll, "GetThreadDescription"):
            self.skipTest("当前 Windows 不支持线程名称")
        current = threads.api(dll, "GetCurrentThread", wt.HANDLE)
        describe = threads.api(dll, "SetThreadDescription", wt.LONG, wt.HANDLE, wt.LPCWSTR)
        ready, stop = threading.Event(), threading.Event()
        status = []

        def worker():
            status.append(describe(current(), "browser-tab-9487-g13"))
            ready.set()
            stop.wait(8)

        task = threading.Thread(target=worker)
        task.start()
        try:
            self.assertTrue(ready.wait(3))
            self.assertGreaterEqual(status[0], 0)
            rows = threads.documents({os.getpid()})
            self.assertEqual(len(rows), 1)
            row = rows[0]
            self.assertEqual((row["pid"], row["tid"]), (os.getpid(), task.native_id))
            self.assertEqual((row["tab"], row["generation"]), (9487, 13))
            self.assertGreaterEqual(row["user_ms"], 0)
            self.assertGreaterEqual(row["kernel_ms"], 0)
        finally:
            stop.set()
            task.join(timeout=3)
        self.assertFalse(task.is_alive())
        self.assertEqual(threads.documents({os.getpid()}), [])


if __name__ == "__main__":
    unittest.main()
