import unittest

from renderer_memory import MIB, STAGES, verify
from renderer_windows import check_stage


def example():
    def row(*sizes):
        members = {pid: (size * MIB, (size - 1) * MIB) for pid, size in enumerate(sizes, 1)}
        return dict(pids=list(members), members=members)

    return dict(empty=row(12, 7, 8), live=row(13, 71, 72), released=row(13, 71, 8), survivor=row(12, 71))


class MemoryTests(unittest.TestCase):
    def test_distinguishes_a_denied_allocation_from_a_renderer_exit(self):
        for outcome in ("denied", "gone-oom", "gone-crashed", "gone-abnormal-exit", "gone-killed"):
            with self.subTest(outcome=outcome):
                output = f"VERVE_MEMORY {outcome}\r\n".encode()
                if outcome == "denied":
                    output += b"VERVE_CUMULATIVE denied\r\n"
                result = verify(example(), output)
                self.assertEqual(result["outcome"], outcome)
                self.assertEqual(result["freed_commit"], 64 * MIB)
                self.assertEqual(result["freed_working"], 64 * MIB)

    def test_an_unrelated_exit_or_success_is_not_an_expected_rejection(self):
        for text in (b"", b"VERVE_MEMORY allocated\n", b"VERVE_MEMORY gone-clean-exit\n", b"VERVE_MEMORY denied\n",
                     b"VERVE_MEMORY denied\nVERVE_CUMULATIVE allocated\n",
                     b"VERVE_MEMORY denied\nVERVE_MEMORY gone-oom\n"):
            with self.subTest(text=text), self.assertRaises(ValueError):
                verify(example(), text)

    def test_live_data_returned_to_memory_cannot_be_inferred_from_commit_alone(self):
        for phase, pid, commit, working in [
            ("live", 3, 72, 7), ("live", 2, 71, None), ("released", 3, 70, 7), ("survivor", 2, 130, 70),
        ]:
            rows = example()
            rows[phase]["members"][pid] = (commit * MIB, working and working * MIB)
            with self.subTest(phase=phase, pid=pid), self.assertRaises(ValueError):
                verify(rows, b"VERVE_MEMORY denied\nVERVE_CUMULATIVE denied\n")

    def test_another_page_cannot_replace_the_surviving_page(self):
        check_stage("survivor", [1, 2], 1, [1, 2, 3], True, STAGES)
        with self.assertRaises(ValueError):
            check_stage("survivor", [1, 4], 1, [1, 2, 3], True, STAGES)


if __name__ == "__main__":
    unittest.main()
