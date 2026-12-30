"""快照发布耗时禁止重复计算传输、错配进程或吞掉不完整日志。"""

import unittest

from renderer_frame_trace import analyze, distribution


FRAME = "verve_frame pid=7 grid_w=5 grid_h=4 damage_w=5 damage_h=4 tiles=0 raster_us=3 tile_us=4 total_us=9"
WORK = "verve_electron_worker pid=7 seq=1 queue_us=10 encode_us=20 send_us=100 write_us=8"
HOST = "verve_electron_host pid=7 seq=1 recv_us=112 decode_us=5 notify_us=1 wake=false"


class FrameTraceTests(unittest.TestCase):
    def test_short_receipts_are_independent_of_pixel_damage_and_log_version(self):
        rows = [FRAME, WORK + " repeat=true", FRAME, WORK.replace("seq=1", "seq=2") + " repeat=false",
                FRAME.replace("tiles=0", "tiles=1"), WORK.replace("seq=1", "seq=3")]
        report = analyze(rows)
        self.assertEqual(report["total"]["worker"], 3)
        self.assertEqual(report["total"]["repeat_known"], 2)
        self.assertEqual(report["by_pixels"]["unchanged"]["repeat"], 1)
        self.assertNotIn("repeat", report["by_pixels"]["changed"])
        with self.assertRaises(ValueError):
            analyze([FRAME, WORK + " repeat=maybe"])

    def test_pair_uses_pid_and_seq_and_does_not_add_write_twice(self):
        rows = [FRAME, HOST, WORK.replace("pid=7", "pid=9"), WORK, HOST.replace("seq=1", "seq=2")]
        result = analyze(rows)
        data = result["total"]
        self.assertEqual(data["paired"], 1)
        self.assertEqual(data["unmatched"], 2)
        self.assertEqual(data["durations"]["publish_us"]["p50"], 48)
        self.assertEqual(result["by_pid"][9]["paired"], 0)
        self.assertEqual(data["full_without_tiles"], 1)

    def test_browser_and_clock_adjustment(self):
        self.assertNotIn("durations", analyze([FRAME])["total"])
        data = analyze([FRAME, WORK, HOST.replace("112", "90")])["total"]
        self.assertEqual((data["paired"], data["negative_clock"]), (0, 1))
        self.assertEqual(distribution(range(1, 21))["p95"], 19)

    def test_unchanged_full_raster_excludes_pixels_partial_damage_and_empty_viewports(self):
        rows = [FRAME, FRAME.replace("tiles=0", "tiles=1"), FRAME.replace("damage_w=5", "damage_w=2"),
                FRAME.replace("grid_w=5", "grid_w=0").replace("damage_w=5", "damage_w=0")]
        data = analyze(rows)["total"]
        self.assertEqual(data["raster_full"], 2)
        self.assertEqual(data["full_without_tiles"], 1)
        self.assertEqual(data["full_without_tiles_raster_us"], 3)
        self.assertEqual(data["raster_sum_us"], 12)

    def test_changed_pixels_use_own_pid_and_keep_unreceived_final_frame(self):
        rows = [FRAME, FRAME.replace("pid=7", "pid=8").replace("tiles=0", "tiles=3"),
                WORK.replace("pid=7", "pid=8").replace("encode_us=20", "encode_us=41"), WORK, HOST]
        report = analyze(rows)
        self.assertEqual(report["total"]["encode_sum_us"], 61)
        groups = report["by_pixels"]
        self.assertEqual(groups["changed"]["encode_sum_us"], 41)
        self.assertEqual(groups["changed"]["unmatched"], 1)
        self.assertEqual(groups["unchanged"]["durations"]["publish_us"]["p95"], 48)

    def test_no_pixel_attribution_if_worker_unknown_missing_or_out_of_order(self):
        second = WORK.replace("seq=1", "seq=2")
        for rows in ([FRAME], [FRAME, second], [FRAME, WORK, FRAME],
                     [FRAME, FRAME, second, WORK], [FRAME, WORK.replace("pid=7", "pid=8")]):
            self.assertNotIn("by_pixels", analyze(rows))

    def test_sent_interval_keeps_original_order_and_cross_boundary_delivery(self):
        rows = [FRAME, WORK, HOST, FRAME + " underlay_hit=1",
                WORK.replace("seq=1", "seq=2").replace("send_us=100", "send_us=150"),
                HOST.replace("seq=1", "seq=2").replace("recv_us=112", "recv_us=155")]
        window = analyze(rows, sent_between=(100, 150))
        self.assertEqual(window["total"]["frames"], 1)
        self.assertEqual(window["total"]["underlay_hits"], 1)
        self.assertEqual(window["by_pixels"]["unchanged"]["paired"], 1)
        self.assertNotIn("underlay_hits", analyze(rows)["total"])
        self.assertEqual(analyze(rows, sent_between=(151, 170))["total"]["frames"], 0)
        for logs, interval in [(rows, (1, 1)), (rows[1:], (100, 150)), ([FRAME], (1, 100))]:
            with self.assertRaises(ValueError):
                analyze(logs, sent_between=interval)

    def test_interleaved_or_duplicate_lines_are_invalid(self):
        for rows in [[FRAME, WORK, WORK], [FRAME, WORK + HOST], [FRAME, "verve_frame pid=7"], []]:
            with self.assertRaises(ValueError):
                analyze(rows)
