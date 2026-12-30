import json
import unittest
from accounts import FIELDS, trace_visit, render, summarize, visit


def sample(a, b):
    def part(start, value):
        c = dict.fromkeys(FIELDS, 0)
        c.update(micro=value, elapsed=100, idle=10, gc_count=1)
        return {"bounds": [start, start+100], "counters": c}

    return {"navigation": 0, "text": 101, "load": 201,
            "accounts navigation..text": part(2, a), "accounts text..load": part(102, b)}


def sample_events():
    events = []
    for i, key in enumerate(("navigation", "text", "load")):
        events.append(dict(cat="browser", name=key, ph="i", ts=i * 101000))
        values = dict.fromkeys(FIELDS, 0)
        values.update(micro=i*12506, gc_count=i, elapsed=i*100000)
        events.append(dict(cat="account", name="totals_us", pid=4, tid=2, args=values, ts=i*100000))
    return events


class Accounts(unittest.TestCase):
    def test_unrounded_trace(self):
        events = sample_events()
        row = visit(trace_visit(events))
        self.assertAlmostEqual(row["micro_ms"], 25.012)
        self.assertEqual(row["gc_count"], 2)
        self.assertAlmostEqual(row["text_offset_ms"], -1)
        self.assertEqual(row["nonidle_ms"], row["micro_ms"])

    def test_backwards_snapshot(self):
        events = sample_events()
        events[-1]["args"]["micro"] = 1
        with self.assertRaises(ValueError):
            trace_visit(events)

    def test_thread_choice(self):
        events = sample_events()
        extra = dict(events[1], tid=7)
        with self.assertRaises(ValueError):
            trace_visit([*events, extra])
        selected = trace_visit([*events, extra, dict(cat="request", name="document", pid=4, tid=2)])
        self.assertAlmostEqual(visit(selected)["micro_ms"], 25.012)

    def test_missing_totals(self):
        events = [e for e in sample_events() if e["cat"] != "account"]
        with self.assertRaises(ValueError):
            trace_visit(events)

    def test_sum_before_median(self):
        inputs = [(str(i), [sample(a, b), sample(0, 0)])
                  for i, (a, b) in enumerate([(1, 90), (2, 2), (90, 1)])]
        cold, warm = summarize(inputs)
        self.assertEqual(cold["median"]["nonidle_ms"], 91)
        self.assertEqual(cold["median"]["gc_count"], 2)
        self.assertEqual(cold["median"]["residual_ms"], 89)
        self.assertEqual(cold["median"]["focus_pct"], 100)
        self.assertEqual(warm["focus_n"], 0)
        self.assertIsNone(json.loads(render([cold, warm]))["复访"]["median"]["focus_pct"])

    def test_ratio_median_and_signed_residual(self):
        rows = []
        for i, (micro, timers) in enumerate([(1, 9), (2, 0), (60, 40)]):
            r = sample(micro, 0)
            r["accounts text..load"]["counters"]["timers"] = timers
            rows.append((str(i), [r, sample(95, 95)]))
        a, b = summarize(rows)
        self.assertEqual(a["median"]["focus_pct"], 60)
        self.assertEqual(b["median"]["residual_ms"], -10)

    def test_invalid(self):
        for value in (-1, None, float("nan"), True):
            with self.assertRaises(ValueError):
                visit(sample(value, 1))
        r = sample(1, 2)
        del r["accounts text..load"]["counters"]["ipc"]
        with self.assertRaisesRegex(ValueError, "ipc"):
            summarize([("轮次", [sample(0, 0), r])])
        with self.assertRaises(ValueError):
            summarize([("轮次", [r])])

    def test_bounds(self):
        for bounds in ([90, 200], [103, 200], [102, 101]):
            r = sample(1, 2)
            r["accounts text..load"]["bounds"] = bounds
            with self.assertRaises(ValueError):
                visit(r)
        with self.assertRaises(ValueError):
            visit(dict(sample(1, 2), text=300))


if __name__ == "__main__":
    unittest.main()
