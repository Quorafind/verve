"""本机烟测只传入测试进程自身的 PID，其余均为合成 PDH 数据。"""

import ctypes as ct
import os
import sys
from time import perf_counter
from types import SimpleNamespace
import unittest
from unittest.mock import patch

import renderer_gpu as gpu


NAME = "pid_12_luid_0x00000000_0x0001abcd_phys_0"


def item(value, name=NAME, status=0):
    return gpu.Item(name, gpu.Value(status, value))


class GpuTests(unittest.TestCase):
    def test_exact_pid_and_instance_only(self):
        # 无关项没有 value，读取它就会触发异常。
        unrelated = [SimpleNamespace(name=name) for name in (
            NAME.replace("12", "123"), NAME.replace("12", "312"), NAME + "#1",
            "x" + NAME, "pid_12", None, "_Total",
        )]
        values = gpu.totals([*unrelated, item(0, status=1)], {12, 33})
        self.assertEqual(values, {12: 0})

    def test_devices_deduplicated_and_invalid_data_not_added(self):
        another = NAME.replace("phys_0", "phys_1")
        second = NAME.replace("abcd", "abce")
        items = [item(2**34), item(2**34, NAME.upper()), item(10, another), item(5, second)]
        self.assertEqual(gpu.totals(items, {12}), {12: 2**34 + 15})
        for bad in (item(-1), item(203), item(1, another, 0x800007D1)):
            self.assertEqual(gpu.totals([item(1), bad], {12}), {12: None})

    def test_formatted_buffer_grows_once(self):
        source = item(2**33)
        calls = []

        def read(handle, flags, size, count, buf):
            self.assertEqual(flags, 0x1400)
            calls.append(flags)
            if buf is None:
                size._obj.value = ct.sizeof(source)
                return gpu.MORE_DATA
            if len(calls) == 2:
                return gpu.MORE_DATA
            count._obj.value = 1
            ct.memmove(buf, ct.byref(source), ct.sizeof(source))
            return 0

        self.assertEqual(gpu.read_counter(read, 99, {12}), {12: 2**33})
        self.assertEqual(len(calls), 4)
        self.assertIsNone(gpu.read_counter(lambda *_: 0x800007d5, 99, {12}))

    @patch.object(gpu.sys, "platform", "win32")
    def test_partial_counters_and_missing_instance(self):
        with patch.object(gpu, "snapshot", return_value={
            "dedicated_bytes": {12: 0}, "shared_bytes": {12: None}, "total_committed_bytes": None,
        }):
            rows = gpu.memory({12, 33})
        self.assertEqual(rows[12]["dedicated_bytes"], 0)
        self.assertIsNone(rows[12]["shared_bytes"])
        self.assertIsNone(rows[12]["total_committed_bytes"])
        self.assertIn("读数无效", rows[12]["reason"])
        self.assertIn("计数器不可用", rows[12]["reason"])
        self.assertIn("无目标 GPU 实例", rows[33]["reason"])
        self.assertTrue(all(rows[33][key] is None for key in gpu.COUNTERS))

    @patch.object(gpu.sys, "platform", "win32")
    def test_unavailable_pdh_preserves_scope_and_does_not_echo_exceptions(self):
        with patch.object(gpu, "snapshot", side_effect=OSError("do not echo")) as snapshot:
            self.assertEqual(gpu.memory(set()), {})
            for pid in (True, 0, -2, 2**32, "12"):
                with self.assertRaises(ValueError):
                    gpu.memory({pid})
            snapshot.assert_not_called()
            self.assertEqual(gpu.memory({12}), {12: dict.fromkeys(gpu.COUNTERS) | {"reason": "PDH 不可用"}})

    @unittest.skipUnless(sys.platform == "win32", "需要 Windows PDH")
    def test_local_python_only(self):
        pid = os.getpid()
        samples = []
        for _ in range(3):
            start = perf_counter()
            rows = gpu.memory({pid})
            samples.append(round((perf_counter() - start) * 1000, 3))
            self.assertEqual(set(rows), {pid})
            row = rows[pid]
            self.assertEqual(set(row), set(gpu.COUNTERS) | {"reason"})
            for key in gpu.COUNTERS:
                if row[key] is not None:
                    self.assertIs(type(row[key]), int)
                    self.assertGreaterEqual(row[key], 0)
            self.assertEqual(bool(row["reason"]), any(row[k] is None for k in gpu.COUNTERS))
        print(f"PDH ms={samples} status={row['reason'] or 'ok'}")


if __name__ == "__main__":
    unittest.main()
