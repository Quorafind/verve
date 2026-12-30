import unittest

from capture import metrics, parse_visits
from triage import verify_phases


def logs(number, gate, frames):
    bench = metrics()

    def fields(keys, value="1"):
        return " ".join(f"{key}={value}" for key in keys.split()
                        if key not in ("pass", "settle_ms"))

    return "\n".join([
        gate, f"[check] pass={number} settle_ms={bench.SETTLE_MS} " + fields(bench._CHECK),
        *[f"[resources] {kind} " + fields(bench._RESOURCE) for kind in ("css", "script")],
        "[trace] accounts: " + fields(bench._ACCOUNTS, "1ms(1)"),
        "[trace] counters: " + fields(bench._COUNTERS) + frames,
        *[f"[trace] style_{kind}: " + fields(bench._STYLE) for kind in ("full", "incremental")],
        "",
    ])


class Capture(unittest.TestCase):
    text = ('url=https://github.com/ final_url=https://github.com/ title="GitHub · Home" '
            'elapsed_ms=10000 paint_items=1 sandbox_clean=true\n') * 2
    gate = "[trace] paint_gate: reason=ready held_ms=12"

    def test_optional_fields(self):
        for gate in ("", self.gate + "\n" + self.gate):
            data = logs(1, gate, " frames_fired=0") + logs(2, self.gate, "")
            with self.assertWarns(UserWarning):
                a, b = parse_visits(self.text, data)
            self.assertNotIn("gate_ms", a)
            self.assertEqual(b["gate_ms"], 12)
            self.assertEqual(a["frames_fired"], 0)
            self.assertNotIn("frames_fired", b)

    def test_console(self):
        data = "".join(logs(i, self.gate, " frames_fired=1") for i in (1, 2))
        for text in (self.text + "url=https://example.org/", self.text.replace("true", "false"),
                     self.text.replace("github.com", "github.com.example"),
                     self.text.replace("Home\"", "Home"), self.text.replace("items=1", "items=0")):
            with self.assertRaises(ValueError):
                parse_visits(text, data)

    def test_trace(self):
        visits = [dict(load_ms=100, first_large_text_list_ms=None, **{"pass": i}) for i in (1, 2)]
        phases = [{"pass": i, "markers_ms": {"load": 100.3}} for i in (1, 2)]
        verify_phases(visits, phases)
        for bad in (phases[:1], phases[::-1]):
            with self.assertRaises(ValueError):
                verify_phases(visits, bad)
        phases[0]["markers_ms"]["load"] = 200
        with self.assertWarns(UserWarning):
            verify_phases(visits, phases)
        visits[1]["first_large_text_list_ms"] = 90
        phases[0]["markers_ms"]["load"] = 100
        with self.assertRaises(ValueError):
            verify_phases(visits, phases)


if __name__ == "__main__":
    unittest.main()
