import unittest

from capture_request import Capture


class AccessoryAsset(unittest.TestCase):
    def setUp(self):
        self.cap = Capture(1, 3)
        self.offer = {"event": "offer", "direction": "rx", "endpoint": 1, "asset": 3,
                      "dynamic": True, "payload_count": 1, "asset_bytes": 100}
        self.desc = b"IM4M" + bytes(26)

    def start(self):
        self.cap.observe(self.offer, self.desc)
        self.cap.observe(dict(self.offer, event="offer-echo", direction="tx"), self.desc)

    def chunk(self, offset, data):
        request = dict(self.offer, event="range-request", direction="tx", offset=offset, requested=len(data))
        self.cap.observe(request, b"")
        return self.cap.observe(dict(request, event="range-response", direction="rx", status=0,
                                     actual=len(data)), data)

    def test_out_of_order_overlap_and_short_capture(self):
        self.start()
        self.assertIsNone(self.chunk(40, b"b" * 60))
        self.assertIsNone(self.chunk(50, b"b" * 20))
        self.assertEqual(self.cap.covered, 60)
        self.assertEqual(self.chunk(0, b"a" * 40 + b"b"), b"a" * 40 + b"b" * 60)

    def test_disagreeing_retry_and_link_reset_fail_closed(self):
        self.start()
        self.chunk(0, b"abc")
        with self.assertRaises(ValueError):
            self.chunk(1, b"x")
        with self.assertRaises(ValueError):
            self.cap.observe({"event": "reset"}, b"")

    def test_other_endpoint_and_unsolicited_ranges_do_not_count(self):
        self.start()
        other = dict(self.offer, event="range-request", direction="tx", endpoint=2, offset=0, requested=100)
        self.cap.observe(other, b"")
        reply = dict(other, direction="rx", endpoint=1, event="range-response", actual=100, status=0)
        self.assertIsNone(self.cap.observe(reply, bytes(100)))
        self.assertEqual(self.cap.covered, 0)

    def test_exact_reoffer_preserves_pending_range_and_wildcard_ends_capture(self):
        self.start()
        self.assertIsNone(self.chunk(0, b"a" * 50))
        request = dict(self.offer, event="range-request", direction="tx", offset=50, requested=50)
        self.cap.observe(request, b"")
        self.cap.observe(self.offer, self.desc)
        reply = dict(request, event="range-response", direction="rx", actual=50, status=0)
        self.assertEqual(self.cap.observe(reply, b"b" * 50), b"a" * 50 + b"b" * 50)
        with self.assertRaisesRegex(ValueError, "different descriptor"):
            self.cap.observe(self.offer, self.desc[:-1] + b"X")
        with self.assertRaisesRegex(ValueError, "withdrew"):
            self.cap.observe(dict(self.offer, event="rescind", asset=0xffff), b"")

    def test_exclude_metrics_and_require_exact_echo(self):
        self.cap.observe(self.offer, b"MTIC" + bytes(26))
        self.assertIsNone(self.cap.descriptor)
        self.cap.observe(self.offer, self.desc)
        with self.assertRaises(ValueError):
            self.cap.observe(dict(self.offer, event="offer-echo", direction="tx"), bytes(30))
