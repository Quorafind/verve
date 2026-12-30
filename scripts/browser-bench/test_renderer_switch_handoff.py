import json
import unittest

import renderer_switch_handoff as handoff


def fixture(isolated=True):
    pids = [11, 12, 13, 14] if isolated else [11] * 4
    count = len(set(pids))
    records, pages, events = [], [], []
    for i, (name, url) in enumerate(handoff.cohorts.SITES):
        page = dict(title=name, url=url, elements=300, links=60, scripts=2, state="complete",
                    loaded=2, images=3, pixels=8192, draft=True, changes=[], seq=0)
        pages.append(page)
        records.append(f"VERVE_PAGE visible {i} {json.dumps(page)}")

    def check(phase, i, seq, elapsed):
        page = dict(pages[i], seq=seq, changes=[True, False] * seq)
        records.append(f"VERVE_SCRIPT {phase} {i} {elapsed} {json.dumps(page)}")

    def mark(phase, at):
        events.append([phase, at])
        records.append(f"VERVE_WINDOWS {phase} " + " ".join(map(str, pids)))

    for i in range(3):
        check("ready", i, 0, 20)
    mark("ready", 100)
    mark("single", 750)
    start = 1000
    for n, (phase, i) in enumerate(handoff.switch.STEPS.items()):
        events.extend([["hide", start], ["show", start+1], ["checked", start+60]])
        check(phase, i, 1 + n//3, 60)
        mark(phase, start+500)
        start += 650
    events.append(["hide", start])
    mark("cold", start+5000)
    events.append(["show", start+5250])
    for i in range(3):
        elapsed = 20*(i+1)
        check("awake", i, 4, elapsed)
        events.append(["checked", start+5250+elapsed])
    mark("awake", start+6310)
    records.append("VERVE_HANDOFF " + json.dumps(events))
    trace = []
    for _, at in events:
        if trace and at - trace[-1]["ms"] < 5:
            continue
        job = dict(cpu_ms=at, kernel_ms=at/4, user_ms=at*3/4, active=count, process_count=count)
        cpu = {str(k): dict(total_ms=at/count) for k in range(count)}
        trace.append(dict(ms=at, span_ms=0.5, job=job, cpu=cpu, working=5000000, pids=pids))
    final = dict(job, active=0, peak_commit_bytes=12345678)
    return ("\n".join(records) + "\n").encode(), trace, final, isolated


class HandoffTest(unittest.TestCase):
    def test_diagnostic_preserves_sites_waits_and_no_capture(self):
        app = handoff.diagnostic_app()
        for _, url in handoff.cohorts.SITES:
            self.assertIn(url, app)
        for anchor in ("await sleep(3000)", "await sample(name, [i], 150)", "await sleep(5000)",
                       "500 - (Date.now() - start)", "await sleep(1000)", "VERVE_HANDOFF"):
            self.assertIn(anchor, app)
        self.assertNotIn("capturePage", app)
        self.assertNotIn("VERVE_HANDOFF", handoff.switch.APP.read_text(encoding="utf8"))

    def test_handoff_partitions_job_and_processes(self):
        pair = {}
        for isolated, role in ((False, "baseline"), (True, "isolated")):
            row = pair[role] = handoff.analyze(*fixture(isolated))
            segments = row["segments"]
            self.assertEqual(segments["python_first"]["tail"]["duration_ms"], 250)
            for phase in list(handoff.switch.STEPS)[1:]:
                parts = segments[phase]
                self.assertEqual(parts["tail"]["cpu_ms"], 150)
                self.assertEqual(sum(s["cpu_ms"] for s in parts.values()), 650)
                self.assertTrue(parts["hide"]["same_sample"])
                self.assertEqual(len(parts["tail"]["process_ms"]), 4 if isolated else 1)
                self.assertEqual(sum(parts["tail"]["process_ms"].values()), 150)
            self.assertEqual(segments["cold"]["tail"]["cpu_ms"], 150)
            self.assertEqual(segments["cold"]["hidden"]["cpu_ms"], 5000)
            self.assertEqual(segments["awake"]["hidden"]["cpu_ms"], 250)
            self.assertEqual(segments["awake"]["script"]["cpu_ms"], 60)
            self.assertEqual(segments["awake"]["settle"]["cpu_ms"], 1000)
        report = handoff.report(dict(runs=[pair], errors={}))
        self.assertIn("后六次 上一窗|900.00|900.00", report)
        self.assertIn("同时重显至全部核验|60.00", report)

    def test_rejects_incomplete_or_conflicting_records(self):
        raw, trace, job, isolated = fixture()
        for a, b in ((b'["show",', b'["hide",'), (b"awake 11 12", b"awake 11 19"),
                     (b"python_first 1 60", b"python_first 1 72"), (b'"draft": true', b'"draft": false')):
            with self.subTest(a=a), self.assertRaises(ValueError):
                handoff.analyze(raw.replace(a, b, 1), trace, job, isolated)
        with self.assertRaisesRegex(ValueError, "25 ms"):
            handoff.analyze(raw, trace[:2] + trace[3:], job, isolated)
        with self.assertRaisesRegex(ValueError, "Job"):
            handoff.analyze(raw, trace, dict(job, active=1), isolated)

    def test_peak_includes_samples_between_marks_but_excludes_foreign_processes(self):
        raw, trace, job, isolated = fixture()
        # 前两次 hide 分别是 1000 和 1650。第一次脚本确认与取样之间人为插入尖峰。
        i = next(i for i, row in enumerate(trace) if row["ms"] == 1500)
        trace.insert(i, dict(trace[i-1], ms=1234, working=11000000))
        trace[0]["working"] = 12000000
        row = handoff.analyze(raw, trace, job, isolated)
        self.assertEqual(row["peaks"]["switch"]["row"]["working"], 11000000)
        self.assertEqual(row["peaks"]["switch"]["step"], "python_first")
        self.assertEqual(row["peaks"]["repeat"]["row"]["working"], 5000000)
        trace[i]["pids"] = [777]
        with self.assertRaisesRegex(ValueError, "PID"):
            handoff.analyze(raw, trace, job, isolated)


if __name__ == "__main__":
    unittest.main()
