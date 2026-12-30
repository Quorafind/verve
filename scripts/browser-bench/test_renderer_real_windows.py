import json
import unittest
from unittest.mock import patch

from renderer_real_windows import SITES, STAGES, observe, page_checks, report


def sample(phase, change=None):
    output = []
    for i, (name, url) in enumerate(SITES):
        output.append(f"VERVE_LOADED {i} 123")
        page = dict(url=url, title=name, state="complete", elements=500, links=100, scripts=7,
                    loaded=5, images=6, pixels=120000, draft=True,
                    changes=[] if phase == "visible" else [True, False])
        if i == 1 and change:
            page.update(change)
        output.append(f"VERVE_PAGE {phase} {i} {json.dumps(page)}")
    if phase == "awake":
        output.append("VERVE_AWAKE_MS 57")
    return ("\r\n".join(output) + "\r\n").encode()


def readings(awake=None, single=False):
    rows = {}
    with patch("renderer_real_windows.cpu_sample",
               side_effect=lambda ids, _: {str(i): {"cpu_ms": 1} for i in range(len(ids))}):
        for i, (phase, count) in enumerate(STAGES.items()):
            pids = [100] * (1 + count) if single else list(range(100, 101 + count))
            n = len(set(pids))
            size = (10 if phase == "visible" else 8) * 2**20
            rows[phase] = dict(pids=pids, members={pid: (size, size) for pid in pids},
                               private=size * n, working=size * n,
                               renderer_working=None if single else size * count, host_working=size, host=size,
                               window_working={str(j): size for j in range(1, n)},
                               job={"cpu_ms": (i + 1) * 100})
            observe(phase, rows, sample(phase, awake if phase == "awake" else None))
    rows["job"] = dict(cpu_ms=600, peak_commit_bytes=42 * 2**20)
    return rows


class RealWindowsTests(unittest.TestCase):
    def test_single_process_has_no_individual_window_resources(self):
        single = readings(single=True)
        self.assertEqual(single["idle"]["window_private"], {})
        self.assertEqual(list(single["visible"]["cpu"]), ["0"])
        text = report([dict(baseline=single, isolated=readings())])
        self.assertIn("| 隐藏静置 | 整树私有工作集 MiB | 8.00 | 32.00 | 24.00 |", text)
        self.assertIn("| 显示 | 宿主 CPU ms | – | 1.00 | – |", text)
        self.assertIn("| 显示 | GitHub CPU ms | – | 1.00 | – |", text)
        self.assertIn("| 显示 | GitHub 专用提交 MiB | – | 10.00 | – |", text)
        self.assertIn("| 恢复 | 三窗应答 ms | 57.00 | 57.00 | 0.00 |", text)

    def test_real_pages_only(self):
        for change in [dict(title="Denied"), dict(url="https://example.com/"), dict(state="loading"),
                       dict(elements=10), dict(links=3), dict(scripts=0), dict(loaded=0),
                       dict(pixels=0), dict(draft=False), dict(changes=[])]:
            with self.subTest(change=change), self.assertRaises(ValueError):
                page_checks(sample("awake", change), "awake")

    def test_rejects_duplicate_records_and_missing_sites(self):
        raw = sample("visible")
        for bad in [raw + raw, raw.split(b"VERVE_PAGE visible 2")[0]]:
            with self.assertRaises(ValueError):
                page_checks(bad, "visible")

    def test_only_github_may_stay_visible_in_mixed_run(self):
        raw = sample("awake")
        mixed = raw.replace(b'[true, false]', b'[]', 1)
        self.assertEqual(page_checks(mixed, "awake", True)["1"]["changes"], [])
        with self.assertRaises(ValueError):
            page_checks(mixed, "awake")
        with self.assertRaises(ValueError):
            page_checks(raw, "awake", True)
        with self.assertRaises(ValueError):
            page_checks(mixed.replace(b'[true, false]', b'[]'), "awake", True)

    def test_rejects_lost_image_or_changed_title_after_resume(self):
        for change in [dict(loaded=3), dict(pixels=80000), dict(title="Python changed")]:
            with self.assertRaises(ValueError):
                readings(change)

    def test_reports_tree_and_per_window_data(self):
        rows = readings()
        self.assertEqual(rows["awake"]["resume_ms"], 57)
        self.assertEqual(rows["idle"]["cpu_ms"], 100)
        self.assertEqual(rows["visible"]["pages"]["2"]["load_ms"], 123)
        self.assertEqual(rows["idle"]["released_working"], 8 * 2**20)
        output = report([dict(baseline=rows, isolated=rows)])
        self.assertIn("| 隐藏静置 | 整树私有工作集 MiB | 32.00 | 32.00 | 0.00 |", output)
        self.assertIn("| 显示 | GitHub CPU ms | 1.00 | 1.00 | 0.00 |", output)
        others = readings()
        others["visible"]["keep_github"] = True
        with self.assertRaises(ValueError):
            report([dict(baseline=rows, isolated=others)])


if __name__ == "__main__":
    unittest.main()
