import unittest

from renderer_pressure import MIB, verify


class PressureTests(unittest.TestCase):
    def setUp(self):
        self.rows = {k: dict(pids=[2, 3, 4], private=(v + 50) * MIB, host=50 * MIB)
                     for k, v in dict(trim=188, held=212, collected=200, critical=244).items()}
        self.out = b"VERVE_PRESSURE draft-ok arrays-ok\r\n"
        self.err = (b"[reclaim] pid=3 level=Trim hidden=false gc=false decoded=0\n"
                    b"[reclaim] pid=3 level=Collect hidden=false gc=true decoded=0\n"
                    b"[reclaim] pid=3 level=Critical hidden=false gc=true decoded=0\n")

    def test_subtracts_host_and_accounts_for_the_new_live_buffer(self):
        commits, returned = verify(self.rows, self.out, self.err)
        self.assertEqual(commits["critical"], 244 * MIB)
        self.assertEqual(returned, 24 * MIB)

    def test_rejects_sibling_only_or_out_of_order_events(self):
        for log in (self.err.replace(b"pid=3", b"pid=4"), self.err.replace(b"Collect", b"Trim"),
                    b"\n".join(reversed(self.err.splitlines())), self.err.replace(b"gc=true", b"gc=false")):
            with self.assertRaises(ValueError):
                verify(self.rows, self.out, log)

    def test_rejects_missing_draft_or_unreleased_data(self):
        with self.assertRaises(ValueError):
            verify(self.rows, b"", self.err)
        self.rows["collected"]["private"] += 20 * MIB
        with self.assertRaises(ValueError):
            verify(self.rows, self.out, self.err)


if __name__ == "__main__":
    unittest.main()
