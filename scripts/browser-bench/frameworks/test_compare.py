"""离线校验。模拟页面、HTTP 请求和双访次记录，不启动浏览器或网络服务。"""

from hashlib import sha256
from io import BytesIO, StringIO
import json
from pathlib import Path
import unittest
from unittest.mock import MagicMock, patch

import compare


ORIGIN = "http://127.0.0.1:12345"
TITLE = "PASS react 192,24,12,24,27552,8131,1,2,3,4,5,6,7,8,9,10,345"
REPORT = (f'url={ORIGIN}/react.html final_url={ORIGIN}/react.html title="{TITLE}" '
          'elapsed_ms=1802 paint_items=1162 sandbox_clean=true\n')
LOG = """[check] pass={} commit_ms=12 first_text_list_ms=16 load_ms=19 display_revisions=22 settle_ms=1800
[trace] accounts: script=4.0ms(2) compile=2.0ms(2) timers=1.0ms(3) micro=6.0ms(9) events=5.0ms(30) frames=0.1ms(24) turn=8.0ms(12) style_forced=3.0ms(25) layout_forced=7.0ms(25) layout_frame=0.2ms(1) idle=1000.0ms(20) ipc=1.0ms(1) file=2.0ms(1)
[trace] counters: style_restyled=22 layout_nodes=345 frames_fired=24
"""
DOUBLE = LOG.format(1) + LOG.format(2)


class Inputs(unittest.TestCase):
    def test_manifest(self):
        info = {"bytes": 1, "sha256": sha256(b"x").hexdigest()}
        files = dict.fromkeys(compare.CASES, info)
        manifest = dict(files=files, count=192, rounds=24, batch=12)

        def load(**changes):
            raw = json.dumps({**manifest, **changes}).encode()
            with patch.object(Path, "read_bytes", side_effect=[raw] + [b"x"] * 5):
                return compare.pages(Path("pages"))[1]

        self.assertEqual(load(), {f"/{k}.html": b"x" for k in compare.CASES})
        self.assertEqual(load(cases=list(compare.CASES)), load())
        legacy = dict.fromkeys(("react", "vue", "js", "ts"), info)
        self.assertEqual(load(files=legacy), {f"/{k}.html": b"x" for k in legacy})
        for wrong in ({"files": {"react": info}}, {"files": {**files, "../extra": info}},
                      {"files": legacy, "cases": list(compare.CASES)},
                      {"cases": list(legacy)},
                      {"files": {**legacy, "unknown": info}},
                      {"files": {k: info for k in files if k != "react"}},
                      {"files": {**files, "hydrate": dict(info, sha256="0" * 64)}},
                      {"files": {**files, "ts": dict(info, bytes=2)}},
                      {"files": {**files, "vue": dict(info, sha256="0" * 64)}},
                      {"count": 0}, {"rounds": 25}, {"batch": 12.0}):
            with self.subTest(wrong=wrong), self.assertRaises(ValueError):
                load(**wrong)

    def test_missing_hydrate_file_is_not_skipped(self):
        info = {"bytes": 1, "sha256": sha256(b"x").hexdigest()}
        raw = json.dumps(dict(files=dict.fromkeys(compare.CASES, info), count=192, rounds=24, batch=12))
        with patch.object(Path, "read_bytes", side_effect=[raw.encode()] + [b"x"] * 4 + [FileNotFoundError()]):
            with self.assertRaises(FileNotFoundError):
                compare.pages(Path("pages"))

    def test_pages_option_and_explicit_hydrate(self):
        args = ["compare.py", "test", "--before", "a", "--after", "b", "--rounds", "1"]
        folder = Path("samples-5").resolve()
        with patch.dict(compare.os.environ, {"VERVE_JS_PROFILE": ""}), patch.object(compare, "pages") as read:
            for names, options, selected in (
                (compare.BASE_CASES, [], compare.BASE_CASES),
                (compare.CASES, [], compare.CASES),
                (compare.CASES, ["--pages", str(folder), "--case", "hydrate"], ("hydrate",)),
            ):
                read.return_value = ({"files": dict.fromkeys(names)}, {})
                with patch("sys.argv", args + options):
                    self.assertEqual(compare.inputs()[3], selected)
                read.assert_called_with(folder if options else compare.ROOT / "pages")
            read.return_value = ({"files": dict.fromkeys(compare.BASE_CASES)}, {})
            with patch("sys.argv", args + ["--case", "hydrate"]), patch("sys.stderr", new_callable=StringIO) as err:
                with self.assertRaises(SystemExit):
                    compare.inputs()
                self.assertIn("--pages", err.getvalue())

    def test_static_server_whitelist_in_memory(self):
        with patch.object(compare, "ThreadingTCPServer") as server, patch.object(compare, "Thread"):
            server.return_value.__enter__.return_value.server_address = ("127.0.0.1", 12345)
            with compare.static_server({"/react.html": b"ok"}) as origin:
                self.assertEqual(origin, ORIGIN)
                address, handler = server.call_args.args
                self.assertEqual(address, ("127.0.0.1", 0))

                def get(path, host="127.0.0.1:12345"):
                    socket = MagicMock()
                    socket.makefile.return_value = BytesIO(
                        f"GET {path} HTTP/1.0\r\nHost: {host}\r\n\r\n".encode())
                    handler(socket, address, server)
                    return b"".join(c.args[0] for c in socket.sendall.call_args_list)

                self.assertIn(b"200 OK", get("/react.html"))
                self.assertIn(b"404", get("/react.html", "other.invalid"))
                for path in ("//react.html", "/../react.html", "/react.html?v=1", "/manifest.json", "/"):
                    self.assertIn(b"404", get(path))


class Results(unittest.TestCase):
    def test_hydrate_checks_its_own_url_and_title(self):
        text = REPORT.replace("react", "hydrate") * 2
        rows = compare.parse("hydrate", ORIGIN, text, DOUBLE, 1800)
        self.assertEqual([r["visit"] for r in rows], [1, 2])
        for wrong in (text.replace("PASS hydrate", "PASS react"), text.replace("/hydrate.html", "/react.html")):
            with self.assertRaises(ValueError):
                compare.parse("hydrate", ORIGIN, wrong, DOUBLE, 1800)

    def test_both_visits_and_non_overlapping_accounts(self):
        self.assertEqual(compare.expected(), [192, 24, 12, 24, 27552, 8131])
        rows = compare.parse("react", ORIGIN, REPORT * 2, DOUBLE, 1800)
        self.assertEqual([r["visit"] for r in rows], [1, 2])
        self.assertEqual(rows[0]["event_update_ms"], 10)
        self.assertEqual(rows[0]["page_active_ms"], 27)
        self.assertEqual(rows[0]["engine_dom_ms"], 10.2)
        self.assertEqual(rows[0]["engine_busy_ms"], 36.3)

    def test_incremental_visits_are_per_navigation(self):
        stats = "[trace] style_incremental: passes=26 dirty=580 visited=1444 changed=290\n"
        log = LOG.format(1) + stats + LOG.format(2) + "[trace] style_full: visited=981\n"
        rows = compare.parse("react", ORIGIN, REPORT * 2, log, 1800)
        self.assertEqual([r["style_incremental_visited"] for r in rows], [1444, 0])

    def test_bad_page_or_bad_report(self):
        for original, replacement in (
            ("PASS react", "PASS vue"), ("27552", "27553"), ("8131", "0"),
            ("paint_items=1162", "paint_items=0"), ("sandbox_clean=true", "sandbox_clean=false"),
            ("final_url=http:", "final_url=https:"), (",345", ",nan"), (",345", ",-1"),
        ):
            with self.subTest(original=original), self.assertRaises(ValueError):
                compare.parse("react", ORIGIN, REPORT + REPORT.replace(original, replacement), DOUBLE, 1800)
        for text in (REPORT, REPORT * 3):
            with self.assertRaises(ValueError):
                compare.parse("react", ORIGIN, text, DOUBLE, 1800)

    def test_wrong_frames_or_navigation(self):
        for change in ("pass=2", "settle_ms=1800", "frames_fired=24", "frames=0.1ms(24)",
                       "layout_nodes=345", "display_revisions=22", "first_text_list_ms=16"):
            with self.subTest(change=change), self.assertRaises((ValueError, KeyError)):
                compare.parse("react", ORIGIN, REPORT * 2, DOUBLE.replace(change, change.split("=")[0] + "=-"), 1800)
        for change in ("frames_fired=24", "frames=0.1ms(24)"):
            with self.assertRaises(ValueError):
                compare.parse("react", ORIGIN, REPORT * 2, DOUBLE.replace(change, change.replace("24", "23")), 1800)

    def test_interleaving(self):
        for cases in (compare.BASE_CASES, compare.CASES, ("hydrate",)):
            plan = list(compare.schedule(cases, 6))
            self.assertEqual(len(plan), len(cases) * 6)
            for case in cases:
                sides = [order for _, key, order in plan if key == case]
                self.assertEqual(sides.count("AB"), 3)
                self.assertTrue(all(a != b for a, b in zip(sides, sides[1:])))

    def test_same_trial_deltas_and_zero_denominator(self):
        def rows(value):
            return [{"visit": 1, "ms": value}, {"visit": 2, "ms": 0}]

        pairs = [dict(case="vue", A=rows(a), B=rows(b)) for a, b in [(1, 12), (10, 9), (12, 10)]]
        summary = compare.summarize(pairs)
        first = summary["vue-1"]["ms"]
        self.assertEqual(first["before"], first["after"])
        self.assertEqual(first["paired_delta"], -1)
        self.assertEqual(first["paired_pct"], -10)
        self.assertEqual(first["lower"], 2)
        self.assertIsNone(summary["vue-2"]["ms"]["paired_pct"])
        pairs[0]["B"].reverse()
        with self.assertRaises(ValueError):
            compare.summarize(pairs)


if __name__ == "__main__":
    unittest.main()
