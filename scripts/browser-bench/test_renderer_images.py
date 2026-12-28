"""仅使用合成页属性和当前 Python 进程，不启动浏览器。"""

import ctypes as ct
import json
import os
import sys
import unittest
from unittest.mock import patch

import renderer_images as images


PAGE = images.PAGESIZE


class ImageTests(unittest.TestCase):
    def test_shared_by_three_processes_counted_once(self):
        exe, lib, other = (1, 88), (1, 89), (2, 89)
        rows = [
            {(exe, 0), (exe, PAGE), (lib, 0)},
            {(exe, 0), (lib, 0), (other, 0)},
            {(exe, 0), (lib, PAGE)},
        ]
        result = images.aggregate(rows, {exe})
        self.assertEqual(result["exe"], dict(union_bytes=2 * PAGE, shared_bytes=PAGE,
                                              single_bytes=PAGE, mapped_bytes=4 * PAGE, reason=None))
        self.assertEqual(result["dll"]["shared_bytes"], PAGE)
        self.assertEqual(result["dll"]["union_bytes"], 3 * PAGE)
        self.assertEqual(result["total"]["mapped_bytes"], 8 * PAGE)
        self.assertEqual(result["total"]["union_bytes"], 5 * PAGE)
        self.assertEqual(result["total"]["shared_bytes"], 2 * PAGE)

    def test_rva_ignores_base_and_rejects_private_invalid_or_bad_pages(self):
        reader = images.Images.__new__(images.Images)
        for base in (0x400000, 0x180000000):
            if base >= 2**(ct.sizeof(ct.c_size_t) * 8):
                continue

            def query(handle, buf, size):
                self.assertEqual(size, ct.sizeof(buf))
                for index, address in enumerate(buf[::2]):
                    page = (address - base) // PAGE
                    buf[2 * index + 1] = {0: 1, 1: 0x8000, 2: 0x80000000 | 0x8001,
                                          3: 0x8001, 4096: 0x800F}.get(page, 0)
                return True

            reader.query = query
            pages = reader.resident(10, base, 4096 * PAGE + 1, (1, 77))
            self.assertEqual(pages, {((1, 77), 3 * PAGE), ((1, 77), 4096 * PAGE)})

    def test_incomplete_dll_does_not_invalidate_main_or_report_partial_total(self):
        result = images.aggregate([{((1, 5), PAGE)}], {(1, 5)}, "模块缺失")
        self.assertEqual(result["exe"]["union_bytes"], PAGE)
        for key in ("dll", "total"):
            self.assertEqual(result[key]["reason"], "模块缺失")
            self.assertIsNone(result[key]["union_bytes"])
            self.assertIsNone(result[key]["mapped_bytes"])

    @patch.object(images.sys, "platform", "win32")
    def test_invalid_pid_denied_and_os_errors_redacted(self):
        with patch.object(images, "Images") as reader:
            for bad in (set(), {False}, {0}, {-1}, {2**32}, {"12"}):
                with self.assertRaises(ValueError):
                    images.memory(bad)
            reader.assert_not_called()
            reader.return_value.collect.side_effect = PermissionError("sensitive name")
            result = images.memory({12})
            self.assertNotIn("sensitive name", json.dumps(result))
            self.assertIsNone(result["total"]["union_bytes"])
            self.assertTrue(result["exe"]["reason"])

    @unittest.skipUnless(sys.platform == "win32", "需要 Windows")
    def test_this_process_only(self):
        result = images.memory({os.getpid()})
        self.assertNotIn(sys.executable, str(result))
        self.assertEqual(result["page_size"], PAGE)
        self.assertGreaterEqual(result["elapsed_ms"], 0)
        for name in ("exe", "dll", "total"):
            group = result[name]
            self.assertIsNone(group["reason"])
            self.assertEqual(group["shared_bytes"], 0)
            self.assertEqual(group["union_bytes"], group["mapped_bytes"])
            self.assertGreater(group["union_bytes"], 0)
        self.assertEqual(result["exe"]["union_bytes"] + result["dll"]["union_bytes"],
                         result["total"]["union_bytes"])


if __name__ == "__main__":
    unittest.main()
