import unittest
from timeline import summarize


def mark(name, t, **args):
    return dict(name=name, cat="browser", ph="i", ts=t, args=args)


def span(t, d, **args):
    return dict(name="renderer.update", cat="layout", ph="X", ts=t, dur=d, args=args)


class Tests(unittest.TestCase):
    def test_union(self):
        events = [mark("navigation", 100), mark("text", 110), mark("observation.end", 120),
                  span(102, 12, full=1), span(103, 1), span(110, 5, restyled=7, relayout_nodes=2),
                  span(120, 1), dict(name="splice_boxes", cat="layout", ph="i", ts=110,
                                     args={"preserved": 9})]
        a, b = summarize(events[::-1])["visits"][0]["phases"]
        self.assertEqual(a["layout"], {"renderer.update": dict(starts=2, full=1,
                                                               union_ms=.008, peak_ms=.008)})
        self.assertEqual(b["layout"]["renderer.update"], dict(starts=1, restyled=7,
                         relayout_nodes=2, union_ms=.005, peak_ms=.005))
        self.assertEqual(b["layout"]["splice_boxes"], dict(starts=1, preserved=9))

    def test_visit_order(self):
        events = [mark("navigation", 10), mark("large_text.half", 20), mark("load", 30),
                  mark("observation.end", 60010), mark("navigation", 61000), mark("load", 62000),
                  mark("observation.end", 66000), dict(span(15, 50000), cat="page")]
        first, second = summarize({"traceEvents": events})["visits"]
        self.assertEqual(first["phases"][1]["from"], "large_text.half")
        self.assertEqual(first["long_page_calls"][0]["duration_ms"], 50)
        self.assertEqual(second["pass"], 2)
        self.assertEqual(second["markers_ms"], {"navigation": 0, "load": 1, "observation.end": 5})
        self.assertNotIn("long_page_calls", second)

    def test_incomplete(self):
        with self.assertRaises(ValueError):
            summarize([mark("navigation", 1), mark("navigation", 2)])
        with self.assertRaises(ValueError):
            summarize([mark("navigation", 1, **{"pass": 1}), mark("observation.end", 3, **{"pass": 2})])


if __name__ == "__main__":
    unittest.main()
