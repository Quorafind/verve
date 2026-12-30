import unittest

from renderer_global_memory import MIB, verify


def sample(b, a=None):
    members = {1: (100 * MIB, 90 * MIB), 2: (b * MIB, b * MIB)}
    if a is not None:
        members[3] = (a * MIB, a * MIB)
    return dict(pids=list(members), members=members)


class GlobalBudgetTests(unittest.TestCase):
    def setUp(self):
        self.output = b"VERVE_GLOBAL RangeError draft-ok retry-ok\r\n"
        self.rows = dict(empty=sample(12, 10), live=sample(12, 106),
                         denied=sample(13, 106), released=sample(13), retry=sample(108))

    def test_host_not_charged(self):
        self.assertEqual(verify(self.rows, self.output)["denied"], 119 * MIB)

    def test_missing_or_duplicate_check(self):
        for copies in (0, 2):
            with self.assertRaises(ValueError):
                verify(self.rows, self.output * copies)

    def test_over_limit_or_unbacked_allocations(self):
        for phase, row in (("denied", sample(108, 106)), ("retry", sample(12)),
                           ("released", sample(90)), ("live", sample(12, 10))):
            with self.subTest(phase=phase), self.assertRaises(ValueError):
                verify({**self.rows, phase: row}, self.output)

    def test_missing_residency(self):
        self.rows["retry"]["members"][2] = (108 * MIB, None)
        with self.assertRaises(ValueError):
            verify(self.rows, self.output)
