import unittest

from renderer_resume_trace import analyze


def log(pid, time, fields):
    return f"verve_resume pid={pid} time_us={time} contents=1 {fields}"


def resume(pid, serial=1):
    return [log(pid, 100, f"stage=visibility_received visible=true serial={serial}"),
            log(pid, 120, "stage=visibility hidden=false changed=true cold=true elapsed_us=15")]


class ResumeTraceTests(unittest.TestCase):
    def test_interleaved_pid_call_and_nested_geometry(self):
        rows = [*resume(2), *resume(3), "unrelated",
                log(3, 102, "stage=script_received call=4"),
                log(2, 111, "stage=script_received call=4"),
                log(2, 165, "stage=resume_layout beat_us=1 observers_us=42"),
                "verve_geometry pid=2 time_us=151 elapsed_us=30",
                log(2, 173, "stage=script hidden=false call=4 elapsed_us=6")]
        a, b = analyze(rows)
        self.assertEqual(a["script"], dict(call=4, received_us=11, wait_us=56, run_us=6, end_us=73))
        self.assertEqual(a["geometry"], [dict(end_us=51, elapsed_us=30)])
        self.assertEqual(a["resume_layout"][0]["observers_us"], 42)
        self.assertNotIn("script", b)
        self.assertNotIn("geometry", b)

    def test_no_borrowing_from_later_or_hidden_calls(self):
        rows = [*resume(2), log(2, 125, "stage=script_received call=3"),
                log(2, 160, "stage=script hidden=true call=3 elapsed_us=3"),
                log(2, 180, "stage=visibility_received visible=false serial=2"),
                log(2, 185, "stage=script_received call=4"),
                log(2, 200, "stage=script hidden=false call=4 elapsed_us=7")]
        self.assertNotIn("script", analyze(rows)[0])

    def test_reject_incomplete_or_ambiguous_data(self):
        received = log(2, 119, "stage=script_received call=4")
        for extra in [["verve_resume pid=2"], [received, received],
                      [received.replace("contents=1", "contents=8")],
                      [received, log(2, 121, "stage=script hidden=false call=4 elapsed_us=3")]]:
            with self.subTest(extra=extra), self.assertRaises(ValueError):
                analyze(resume(2) + extra)
        with self.assertRaises(ValueError):
            analyze([])
