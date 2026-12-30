import io
from contextlib import redirect_stdout
from subprocess import CompletedProcess
import unittest
from unittest.mock import patch

import renderer_gc_cost as cost


def sample(phases=cost.PHASES, live=12000000, dead=100000, shift=0):
    rows = ["phase,full,cycles,elapsed_us,gc_us,live_bytes"]
    for i, name in enumerate(phases):
        size = dead if name == "dead" else live
        rows.append(f"{name},1,{(999 if i == 3 else i) + shift},20,15,{size}")
    data = CompletedProcess([], 0, stdout="\n".join(rows).encode())
    with patch.object(cost.subprocess, "run", return_value=data) as run:
        result = cost.measure("probe.exe")
    run.assert_called_once_with(["probe.exe"], capture_output=True, timeout=59)
    return result


def feedback_sample(override=None):
    fields = ["phase", *cost.METRICS, *cost.FEEDBACK_METRICS]
    rows = [",".join(fields)]
    for phase in cost.FEEDBACK_PHASES:
        hot = phase in ("warm", "rewarm")
        row = dict(phase=phase, full=0 if hot else 2, cycles=570, elapsed_us=30,
                   gc_us=0 if hot else 20, live_bytes=100000 if phase == "dead" else 12000000,
                   jit_entries=1024 if hot else 0, live_code_bytes=4096 if hot else 0,
                   feedback_vectors=3 if hot else 0, call_sites=2 if hot else 0)
        if override and override[0] == phase:
            row[override[1]] = override[2]
        rows.append(",".join(str(row[k]) for k in fields))
    data = CompletedProcess([], 0, stdout="\n".join(rows).encode())
    with patch.object(cost.subprocess, "run", return_value=data) as run:
        result = cost.measure("probe.exe", feedback=True)
    run.assert_called_once_with(["probe.exe", "--feedback"], capture_output=True, timeout=59)
    return result


class GcCostTest(unittest.TestCase):
    def test_quiet_median_and_paired_difference(self):
        pairs = [dict(base=sample(shift=a), candidate=sample(shift=b))
                 for a, b in ((100, 50), (105, 20), (150, 100))]
        result = io.StringIO()
        with redirect_stdout(result):
            cost.report(pairs)
        self.assertIn("quiet cycles 107 52 -50\n", result.getvalue())

    def test_require_complete_graph_and_reclamation(self):
        for options in (dict(phases=cost.PHASES[:-1]), dict(live=100000), dict(dead=10000000)):
            with self.subTest(options=options), self.assertRaises(ValueError):
                sample(**options)

    def test_rewarm_and_release_have_separate_counters(self):
        pair = dict(base=feedback_sample(), candidate=feedback_sample(("used", "full", 1)))
        result = io.StringIO()
        with redirect_stdout(result):
            cost.report([pair])
        self.assertIn("rewarm jit_entries 1024 1024 0\n", result.getvalue())
        self.assertIn("used full 2 1 -1\n", result.getvalue())

    def test_require_real_call_sites_jit_and_detachment(self):
        for invalid in (("warm", "feedback_vectors", 1), ("warm", "live_code_bytes", 0),
                        ("rewarm", "jit_entries", 0), ("rewarm", "call_sites", 0),
                        ("first", "feedback_vectors", 1), ("quiet2", "full", 0),
                        ("used", "live_bytes", 100), ("dead", "cycles", "")):
            with self.subTest(invalid=invalid), self.assertRaises(ValueError):
                feedback_sample(invalid)
