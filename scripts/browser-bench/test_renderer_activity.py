import unittest

from renderer_activity import analyze


def frame(time, lazy, ran=1, pid=7, contents=1):
    return (f"verve_resume pid={pid} contents={contents} time_us={time} "
            f"stage=activity_frame ran={ran} animation_us=93 raf_us=1 "
            f"lazy_us={lazy} observers_us=0")


def webgl(time, pid=7, op="image", size=4):
    return (f"verve_webgl pid={pid} time_us={time} canvas=2 op={op} "
            f"source=buffer bytes={size} elapsed_us=38")


class ActivityTests(unittest.TestCase):
    def test_disjoint_intervals_and_first_slow_frame(self):
        lines = [
            frame(100, 6000), frame(120, 6000, pid=8), frame(140, 6000, contents=2),
            frame(200, 5000, ran=0), frame(250, 6000), frame(300, 6000),
            frame(310, 5001, ran=3), frame(400, 8000), frame(401, 7000),
        ]
        result = analyze(lines, pid=7, contents=1, intervals=[(100, 200), (300, 400)])
        self.assertEqual(result["frames"], 3)
        self.assertEqual(result["callbacks"], 4)
        self.assertEqual(result["frame_lazy_us"], 18001)
        self.assertEqual(result["first_slow_frame_us"], 210)

    def test_slow_tick_is_not_a_slow_frame(self):
        lines = [
            "verve_resume pid=7 contents=1 time_us=150 stage=activity_tick "
            "beat_us=209 lazy_us=6000 sampling_us=0 microtasks_us=0",
            frame(200, 5000),
        ]
        result = analyze(lines, pid=7, contents=1, intervals=[(100, 200)])
        self.assertEqual(result["tick_lazy_us"], 6000)
        self.assertEqual(result["frame_lazy_us"], 5000)
        self.assertIsNone(result["first_slow_frame_us"])

    def test_webgl_totals_and_unavailable_attribution(self):
        args = dict(pid=7, contents=1, intervals=[(100, 200)])
        lines = [webgl(100), webgl(110, pid=8), webgl(150), webgl(160, size=8),
                 webgl(200, op="readback", size=32)]
        self.assertEqual(analyze(lines, **args)["webgl"], {
            "image": dict(calls=2, bytes=12, elapsed_us=76),
            "readback": dict(calls=1, bytes=32, elapsed_us=38),
        })
        self.assertIsNone(analyze(lines, shared_pid=True, **args)["webgl"])
        self.assertIsNone(analyze([webgl(110, pid=8)], **args)["webgl"])
        self.assertEqual(analyze([webgl(100)], **args)["webgl"], {})

    def test_invalid_records(self):
        for line in (frame(150, 1) + " lazy_us=2", frame(150, -1),
                     frame(150, 1).replace(" raf_us=1", ""), webgl(150, size=-1)):
            with self.subTest(line=line), self.assertRaises(ValueError):
                analyze([line], pid=7, contents=1, intervals=[(100, 200)])

    def test_invalid_intervals(self):
        for intervals in ([(200, 100)], [(100, 200), (190, 300)], [(300, 400), (100, 200)]):
            with self.subTest(intervals=intervals), self.assertRaises(ValueError):
                analyze([frame(150, 1)], pid=7, contents=1, intervals=intervals)


if __name__ == "__main__":
    unittest.main()
