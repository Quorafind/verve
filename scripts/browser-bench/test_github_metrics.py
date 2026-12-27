"""离线合成样本，不依赖本机抓取结果。"""

import unittest

from github_metrics import parse_bench, parse_live, parse_positions, parse_sweep


REPORT = (
    'url=https://github.com/ final_url=https://github.com/ title="GitHub · Example" '
    'elapsed_ms=990 paint_items=30 sandbox_clean=true\n'
)
RESOURCE = "count=9 unique=7 first_start_ms=12 last_end_ms=35 longest_ms=20"
STYLE = "dirty=2 visited=8 changed=1 refresh_ms=2.0 diff_ms=0.1 animation_ms=0.2"


def trace(number):
    return f"""[startup] wall_ms=500
[check] pass={number} commit_ms=10 first_list_ms=30 first_text_list_ms=40 first_large_text_start_ms=- first_large_text_list_ms=- first_large_text_opaque_ms=- load_ms=200 display_revisions=7 settle_ms=790
[resources] css {RESOURCE}
[resources] script {RESOURCE}
[trace] accounts: script=2.3ms(2) compile=3.4ms(1) timers=5.0ms(6) micro={number}.5ms(4) events=2.3ms(3) frames=1.2ms(1) turn=6.7ms(1) style_forced=1.1ms(1) style_frame=2.2ms(2) layout_forced=3.2ms(1) layout_frame=1.6ms(2) idle=5.3ms(4)
[trace] counters: style_dirty=4 style_restyled=2 style_full=1 layout_nodes=10 layout_full=2
[trace] style_full: passes=1 {STYLE}
[trace] style_incremental: passes=2 {STYLE}
"""


STDOUT = REPORT * 2
STDERR = trace(1) + trace(2) + "[check] screenshot_and_png_ms=90\n"
ROW = (
    "width   event 0.16/0.18  style 8.25/9.78  layout 30.02/32.49  "
    "list 1.27/1.76  total 39.73/43.43 ms (p50/p95)  full=0/32\n"
)


class LiveTests(unittest.TestCase):
    def test_separate_passes_and_numeric_only(self):
        stderr = STDERR.replace("first_large_text_list_ms=-", "first_large_text_list_ms=55", 1)
        first, repeat = parse_live(STDOUT, stderr.replace("\n", "\r\n"))
        self.assertEqual((first["pass"], repeat["pass"]), (1, 2))
        self.assertEqual((first["micro_ms"], repeat["micro_ms"]), (1.5, 2.5))
        self.assertEqual((first["style_ms"], first["layout_ms"]), (3.3, 4.8))
        self.assertEqual(first["style_visited"], 16)
        self.assertEqual(first["css_unique"], 7)
        self.assertEqual(first["script_unique"], 7)
        self.assertEqual(first["first_large_text_list_ms"], 55)
        self.assertIsNone(repeat["first_large_text_list_ms"])
        for row in (first, repeat):
            self.assertTrue(all(v is None or type(v) in (int, float) for v in row.values()))

    def test_invalid_navigation(self):
        for old, new in (
            ("final_url=https://github.com/", "final_url=https://github.com/login"),
            ("url=https://github.com/", "url=https://github.com.invalid/"),
            ("GitHub · Example", "NotGitHub"),
            ("sandbox_clean=true", "sandbox_clean=false"),
            ("paint_items=30", "paint_items=0"),
        ):
            with self.subTest(old=old), self.assertRaises(ValueError):
                parse_live(REPORT + REPORT.replace(old, new), STDERR)

    def test_incomplete_or_invalid_pass(self):
        for old, new in (
            ("pass=2", "pass=1"), ("load_ms=200", "load_ms=-"),
            ("first_large_text_list_ms=-", ""), ("unique=7", "unique=10"),
            ("micro=1.5ms(4)", ""), ("style_frame=2.2ms(2)", "style_frame=nanms(2)"),
            ("visited=8", ""), ("style_full=1", "style_full=1 style_full=1"),
            ("[resources] css", "[resources] script"),
            ("[trace] style_incremental:", "[trace] style_full:"),
        ):
            with self.subTest(old=old), self.assertRaises(ValueError):
                parse_live(STDOUT, STDERR.replace(old, new, 1))
        for out, err in ((REPORT, STDERR), (STDOUT, trace(1)), (STDOUT, STDERR + trace(2))):
            with self.assertRaises(ValueError):
                parse_live(out, err)


class BenchTests(unittest.TestCase):
    def test_scenarios(self):
        second = ROW.replace("width", "breakpoint").replace("0/32", "32/32")
        result = parse_bench(ROW + second, ("width", "breakpoint"))
        self.assertEqual(result["width"], {
            "event": [0.16, 0.18], "style": [8.25, 9.78], "layout": [30.02, 32.49],
            "list": [1.27, 1.76], "total": [39.73, 43.43], "full": 0,
        })
        self.assertEqual(result["breakpoint"]["full"], 32)

    def test_resize_distinguishes_layout_and_style_work(self):
        new = ROW.strip() + " layout_full=32/32 relayout_nodes=0/2106\n"
        result = parse_bench(new, ("width",))["width"]
        self.assertEqual(result["full"], 0)
        self.assertEqual(result["layout_full"], 32)
        self.assertEqual(result["relayout_nodes"], [0, 2106])
        with self.assertRaises(ValueError):
            parse_bench(new + ROW.replace("width", "height"), ("width", "height"))
        for old, bad in (("32/32", "1/31"), ("32/32", "33/32"), ("0/2106", "12/1"),
                         ("0/2106", "0.1/2"), (" relayout_nodes=0/2106", "")):
            with self.subTest(bad=bad), self.assertRaises(ValueError):
                parse_bench(new.replace(old, bad), ("width",))
        with self.assertRaises(ValueError):
            parse_bench(new.replace("width", "paint"), ("paint",))

    def test_invalid_rows(self):
        for raw in ("", ROW * 2, ROW.replace("width", "height"), ROW.replace("0/32", "1/31"),
                    ROW.replace("0/32", "33/32"), ROW.replace("0.18", "0.12"),
                    ROW.replace("8.25", "nan"), ROW.replace("event", "style")):
            with self.subTest(raw=raw), self.assertRaises(ValueError):
                parse_bench(raw, ("width",))
        with self.assertRaises(ValueError):
            parse_bench(ROW, ("width", "height"))


def sweep_logs():
    sizes = ("740x660 767x660 768x660 769x660 975x660 975x695 1011x695 1012x695 "
             "1013x695 1190x748 1279x748 1280x748 1281x748 1366x768").split()
    labels = [f"first {a}->{b}" for a, b in zip(sizes, sizes[1:])]
    labels += [f"return {a}->{b}" for a, b in zip(sizes[::-1], sizes[-2::-1])]
    labels += ["first 740x660->975x660", "return 975x660->740x660"]
    flags = "full=true elements=146"
    times = "event 2.361  style 7.773  layout 30.383  list 1.735  total 42.251 ms"
    return (
        "\n".join(f"{s} CSS px {flags} containers=true boxes=2106 ok" for s in labels),
        "\n".join(f"{s} CSS px  {times}  {flags} layout_full=false relayout_nodes=0"
                  for s in labels),
    )


class ExtendedTests(unittest.TestCase):
    def test_sweep(self):
        steps = parse_sweep(*sweep_logs())
        self.assertEqual(len(steps), 28)
        self.assertEqual(steps[-1], {
            "leg": "return", "start": "975x660", "end": "740x660",
            "event": 2.361, "style": 7.773, "layout": 30.383, "list": 1.735,
            "total": 42.251, "full": True, "elements": 146, "layout_full": False,
            "relayout_nodes": 0,
        })

    def test_invalid_sweep(self):
        check, perf = sweep_logs()
        for old, new in (("first", "return"), ("767x660", "766x660"), ("CSS px", "px"),
                         ("first 740x660", "first 975x660")):
            with self.subTest(old=old), self.assertRaises(ValueError):
                parse_sweep(check.replace(old, new), perf.replace(old, new))
        for old, new in (("full=true", "full=false"), ("elements=146", "elements=0"),
                         ("30.383", "nan"), ("nodes=0", "nodes=-1")):
            with self.subTest(old=old), self.assertRaises(ValueError):
                parse_sweep(check, perf.replace(old, new, 1))
        with self.assertRaises(ValueError):
            parse_sweep(check.replace(" ok", "", 1), perf)
        with self.assertRaises(ValueError):
            parse_sweep(check, perf.rsplit("\n", 1)[0])

    def test_positions(self):
        names = ("absolute.x absolute.y relative.x relative.y translate.x translate.y "
                 "transform.x transform.y svg.x svg.y").split()
        check = "\n".join(f"{name} move and restore ok" for name in names)
        row = ROW.strip().replace("full=0", "full=32") + " relayout_nodes=0/406"
        perf = "\n".join(row.replace("width", name) for name in names)
        result = parse_positions(check, perf)
        self.assertEqual(list(result), names)
        self.assertEqual(result["svg.y"]["full"], 32)
        self.assertEqual(result["svg.y"]["relayout_nodes"], [0, 406])
        self.assertEqual(result["relative.x"]["style"], [8.25, 9.78])
        with self.assertRaises(ValueError):
            parse_positions(check.replace("svg.y", "svg.x"), perf)
        for old, new in (("svg.y", "svg.x"), ("0/406", "407/406"), ("0/406", "0.1/2"),
                         ("32/32", "31/31"), ("relayout_nodes=0/406", "")):
            with self.subTest(old=old), self.assertRaises(ValueError):
                parse_positions(check, perf.replace(old, new, 1))
