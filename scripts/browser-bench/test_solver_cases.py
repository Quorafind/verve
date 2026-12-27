"""仅使用临时小样本与模拟进程，不启动布局基准。"""
import json
import subprocess
import unittest
from hashlib import sha256
from pathlib import Path
from tempfile import TemporaryDirectory
from unittest.mock import patch

from solver_cases import CASES, SWEEP_STEPS, prepare, render, run_bench, samples, verify_steps


ROWS = [
    f"{leg} {start}->{end} CSS px full=false elements=19 containers=true boxes=22 ok"
    for leg, start, end in SWEEP_STEPS
]


class SolverCasesTest(unittest.TestCase):
    def setUp(self):
        temp = TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.output = Path(temp.name)
        self.bench = self.output / "provider_bench"
        self.bench.write_bytes(b"mock")
        data = render("clamp", 0, 407681012).encode()
        self.files = {
            "case-a.html.txt": data,
            "manifest.sha256": f"{sha256(data).hexdigest()}  case-a.html.txt\n".encode(),
        }

    def test_first_family_matches_original_fixture(self):
        with patch.dict(CASES, {"clamp": CASES["clamp"]}, clear=True):
            files = samples()
        self.assertEqual(len(files["manifest.sha256"].splitlines()), 16)
        self.assertEqual(
            sha256(files["case-000-clamp-00.html.txt"]).hexdigest(),
            "3f4d32f70c191c78cc684aea65c1cb9a0f329bf7cded8c26c130dd80f83b5658",
        )

    def test_check_never_creates_and_generate_never_overwrites(self):
        with self.assertRaises(FileNotFoundError):
            prepare(self.output, self.files, True)
        self.assertFalse((self.output / "case-a.html.txt").exists())
        prepare(self.output, self.files, False)
        prepare(self.output, self.files, True)
        conflict = {**self.files, "manifest.sha256": b"other"}
        with self.assertRaises(ValueError):
            prepare(self.output, conflict, False)
        prepare(self.output, self.files, True)

    def test_strict_sweep(self):
        self.assertEqual(verify_steps("\n".join(ROWS)), 28)
        for invalid in [ROWS[:-1], ROWS + ROWS[:1], ROWS[::-1], [ROWS[0]] * 28,
                        [ROWS[0].replace("ok", "fail"), *ROWS[1:]]]:
            with self.assertRaises(ValueError):
                verify_steps("\n".join(invalid))

    @patch("solver_cases.subprocess.run")
    def test_result_and_exclusive_run(self, launch):
        def success(command, **kwargs):
            self.assertEqual(command[-2:], ["--sweep", "--verify"])
            self.assertEqual(kwargs["timeout"], 59)
            self.assertTrue(kwargs["check"])
            kwargs["stdout"].write("\n".join(ROWS).encode())

        launch.side_effect = success
        prepare(self.output, self.files, False)
        result = run_bench(self.output, self.files, self.bench, "run-1")
        saved = self.output / "run-1" / "result.json"
        self.assertEqual(json.loads(saved.read_text(encoding="utf-8")), result)
        self.assertEqual(result["verified_steps"], 28)
        self.assertEqual(result["bench_sha256"], sha256(b"mock").hexdigest())
        self.assertFalse(result["failures"])
        with self.assertRaises(FileExistsError):
            run_bench(self.output, self.files, self.bench, "run-1")
        with self.assertRaises(ValueError):
            run_bench(self.output, self.files, self.bench, "../other")
        launch.assert_called_once()

    @patch("solver_cases.subprocess.run")
    def test_failed_process_and_invalid_output_are_not_counted(self, launch):
        prepare(self.output, self.files, False)
        launch.side_effect = [subprocess.TimeoutExpired("mock", 59),
                              subprocess.CalledProcessError(2, "mock"), None]
        for key in ("timeout", "exit", "empty"):
            result = run_bench(self.output, self.files, self.bench, key)
            self.assertIn("case-a.html.txt", result["failures"])
            self.assertEqual(result["verified_steps"], 0)


if __name__ == "__main__":
    unittest.main()
