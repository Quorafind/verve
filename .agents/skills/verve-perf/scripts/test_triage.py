import unittest

from triage import visit_notes, render
from timeline import summarize


def visit(half):
    check = dict(load_ms=90, first_large_text_list_ms=half, gate="timeout")
    times = {"navigation": 0, "text": 15, "load": 90, "observation.end": 6600}
    if half is not None:
        times["large_text.half"] = half
    trace = summarize([dict(name=name, cat="browser", ph="i", ts=ts*1000)
                       for name, ts in times.items()])["visits"][0]
    return "\n".join(visit_notes(check, trace))


class Triage(unittest.TestCase):
    def test_missing(self):
        text = visit(None)
        self.assertIn("未观察到大字半显", text)
        self.assertIn("已触及保护时间", text)
        self.assertIn("**首段文字 → load**", text)
        self.assertNotIn("观察结束", text)

    def test_order(self):
        self.assertIn("之前 5.0 ms", visit(85))
        self.assertIn("同一毫秒", visit(90))
        self.assertIn("**load → 大字半显**", visit(200))

    def test_incomplete(self):
        with self.assertRaises(ValueError):
            render({"visits": []}, [])


if __name__ == "__main__":
    unittest.main()