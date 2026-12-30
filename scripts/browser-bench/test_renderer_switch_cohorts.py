import json
from pathlib import Path
import unittest
from unittest.mock import patch

from renderer_switch_cohorts import MIB, SITES, STAGES, STEPS, paired, read_pairs, report, summarize


def sample(single):
    pages = {str(i): dict(url=url, draft=True, state="complete", scripts=5, pixels=6000, elements=400)
             for i, (_, url) in enumerate(SITES, 1)}
    run = dict(job=dict(process_count=1 if single else 4, active=0, cpu_ms=200, peak_commit_bytes=99*MIB))
    for phase in STAGES:
        row = run[phase] = dict(pids=[1]*4 if single else [1, 2, 3, 4], cpu_ms=10, working=50*MIB)
        if phase not in ("cold", "single"):
            indices = [STEPS[phase]] if phase in STEPS else range(3)
            row["checks"] = [dict(index=i, page=pages[str(i+1)], script_ms=3+i) for i in indices]
    run["ready"]["pages"] = pages
    run.update(summarize(run, no_capture=True))
    return run


def batch():
    return dict(status="complete", graphical=True, gpu_memory=False, baseline_renderer_process=False,
                sha256=dict.fromkeys(("app", "baseline", "isolated"), "a"*64),
                runs=[dict(baseline=sample(True), isolated=sample(False))])


def with_counters():
    data = batch()
    for run in data["runs"][0].values():
        count = run["job"]["process_count"]
        cpu = kernel = 0
        for phase in STAGES:
            cpu += run[phase]["cpu_ms"]
            kernel += list(STEPS).index(phase) + 1 if phase in STEPS else 1
            run[phase]["job"] = dict(cpu_ms=cpu, user_ms=cpu - kernel, kernel_ms=kernel,
                                     process_count=count, active=count)
        run["job"].update(user_ms=150, kernel_ms=50)
    return data


def read(*batches, include_completed_pairs=False):
    folders = [Path(f"run{i}") for i in range(len(batches))]
    with patch.object(Path, "resolve", lambda p, strict: p), patch.object(
            Path, "read_bytes", side_effect=[json.dumps(d).encode() for d in batches]):
        return read_pairs(folders, include_completed_pairs=include_completed_pairs)


class SwitchCohortsTest(unittest.TestCase):
    def test_incomplete_batches_use_only_their_own_finished_prefix(self):
        first = with_counters()
        first["status"] = "incomplete"
        first["runs"].append({})
        second = with_counters()
        second["status"] = "failed"
        second["runs"][0].pop("isolated")
        third = with_counters()
        third["status"] = "partial"
        third["runs"].append({"isolated": with_counters()["runs"][0]["isolated"]})
        empty = {**with_counters(), "status": "incomplete", "runs": []}
        with self.assertRaises(ValueError):
            read(first, second, third)
        pairs = read(first, second, third, empty, batch(), include_completed_pairs=True)
        self.assertEqual([k for k, _, _ in pairs], ["run0#1", "run2#1", "run4#1"])
        text = report(pairs)
        for s in ("run0#2", "run1#1", "run2#2", "run3", "纳入 3/6", "全部（3/3 对）"):
            self.assertIn(s, text)
        self.assertIn("候选 27 次脚本", text)
        with self.assertRaisesRegex(ValueError, "没有完整"):
            read(second, empty, include_completed_pairs=True)

    def test_partial_mode_cannot_skip_bad_metadata_or_invalid_samples(self):
        for edit in (
            lambda d: d["sha256"].update(app="b"*64),
            lambda d: d.update(gpu_memory=True),
            lambda d: d.update(status="complete"),
            lambda d: d["runs"].insert(0, {}),
            lambda d: d["runs"][-1].update(unknown={}),
            lambda d: d["runs"].pop(),
            lambda d: d["runs"][0]["baseline"].pop("wiki_first"),
            lambda d: d["runs"][0]["isolated"]["github_first"].update(pids=[1]*4),
            lambda d: d["runs"][0]["isolated"]["github_first"]["job"].update(user_ms=0),
            lambda d: d["runs"][-1]["isolated"]["ready"]["pages"]["1"].pop("scripts"),
        ):
            data = with_counters()
            data["status"] = "incomplete"
            data["runs"].append({"isolated": with_counters()["runs"][0]["isolated"]})
            edit(data)
            with self.subTest(edit=edit), self.assertRaises(ValueError):
                read(with_counters(), data, include_completed_pairs=True)
        bad = {**batch(), "status": "incomplete", "runs": [{}]}
        bad["sha256"]["baseline"] = "bad"
        with self.assertRaises(ValueError):
            read(bad, batch(), include_completed_pairs=True)

    def test_job_deltas_follow_target_windows_in_both_modes(self):
        _, single, isolated = read(with_counters())[0]
        for result in (single, isolated):
            for label, cpu, kernel in (("九次切换", 90, 45), ("首三次", 30, 6), ("后六次", 60, 39),
                                       ("后六次 GitHub 前台", 20, 15), ("后六次其他前台", 40, 24)):
                self.assertEqual(result.metrics[label + " CPU ms"], cpu)
                self.assertEqual(result.metrics[label + "内核态 CPU ms"], kernel)
                self.assertEqual(result.metrics[label + "用户态 CPU ms"], cpu - kernel)
        text = report(read(with_counters()))
        self.assertIn("上一窗仍可见的约 150 ms", text)
        self.assertIn("后六次内核态 CPU ms|39.00|39.00", text)

    def test_old_reports_keep_totals_without_inventing_kernel_times(self):
        for pairs in (read(batch()), read(with_counters(), batch()), read(batch(), with_counters())):
            text = report(pairs)
            self.assertIn("后六次 GitHub 前台 CPU ms|20.00|20.00", text)
            self.assertNotIn("内核态 CPU ms|", text)

    def test_reject_missing_decreasing_or_conflicting_cpu_counters(self):
        for edit in (
            lambda r: r["single"].pop("job"),
            lambda r: r["wiki_third"]["job"].pop("kernel_ms"),
            lambda r: r["github_third"]["job"].update(user_ms=float("inf")),
            lambda r: r["github_third"]["job"].update(kernel_ms=1, user_ms=109),
            lambda r: r["python_second"]["job"].update(kernel_ms=0),
            lambda r: r["python_second"]["job"].update(cpu_ms=61, user_ms=49),
            lambda r: r["wiki_first"]["job"].update(active=4),
        ):
            data = with_counters()
            edit(data["runs"][0]["baseline"])
            with self.subTest(edit=edit), self.assertRaises(ValueError):
                read(data)

    def test_nested_groups_keep_pairs_and_nearest_rank(self):
        data = [batch() for _ in range(4)]
        for i, (site, key) in enumerate((("1", "pixels"), ("1", "elements"), ("3", "scripts"))):
            data[i]["runs"][0]["isolated"]["ready"]["pages"][site][key] += 1
        for i, d in enumerate(data):
            candidate = d["runs"][0]["isolated"]
            candidate["github_first"]["checks"][0]["script_ms"] = 60+i
            candidate.update(summarize(candidate, no_capture=True))
        text = report(read(*data))
        self.assertIn("全部（4/4 对）", text)
        self.assertIn("相同（3/4 对）\n\nrun1#1、run2#1、run3#1", text)
        self.assertIn("相同（2/4 对）\n\nrun2#1、run3#1", text)
        self.assertIn("相同（1/4 对）\n\nrun3#1", text)
        self.assertIn("首次切回 GitHub 脚本 ms|3.00|61.50|+58.50", text)
        self.assertIn("候选 36 次脚本 P50 / P95 / 最大值 ms 为 4.00 / 62.00 / 63.00", text)
        self.assertIn("三站各自脚本、像素、元素相同（0/1 对）", report(read(data[0])))

    def test_change_is_paired_and_ties_do_not_count_as_lower(self):
        a, b, diff, ratio, lower = paired([1, 4, 9], [10, 3, 9])
        self.assertEqual((a, b, diff, ratio, lower), (4, 9, 0, 0, 1))
        self.assertIsNone(paired([0, 1], [1, 0])[3])

    def test_reject_mixed_or_incomplete_measurements(self):
        for edit in (lambda r: r.pop("single"), lambda r: r["ready"].update(fixture={}),
                     lambda r: r["ready"]["pages"]["2"].pop("elements"),
                     lambda r: r["wiki_second"]["checks"][0].update(pixel_ms=50),
                     lambda r: r["awake"]["checks"][0].update(captures=1),
                     lambda r: r["cold"].update(working=None),
                     lambda r: r["switch"].update(cpu_ms=1),
                     lambda r: r["github_first"]["checks"][0].update(script_ms=float("nan"))):
            data = batch()
            edit(data["runs"][0]["baseline"])
            with self.subTest(edit=edit), self.assertRaises(ValueError):
                read(batch(), data)
        for change in (dict(status="incomplete"), dict(gpu_memory=True), dict(runs=[]),
                       dict(sha256=dict.fromkeys(("app", "baseline", "isolated"), "f"*64))):
            with self.subTest(change=change), self.assertRaises(ValueError):
                read(batch(), {**batch(), **change})

    def test_duplicate_directory_cannot_weight_a_pair_twice(self):
        with patch.object(Path, "resolve", return_value=Path("same/summary.json")), patch.object(
                Path, "read_bytes", return_value=json.dumps(batch()).encode()):
            with self.assertRaisesRegex(ValueError, "重复目录"):
                read_pairs([Path("one"), Path("alias")])
