import unittest

from progress import events, progress


class RangeCorrelation(unittest.TestCase):
    archive = {"version": [9, 1, 47, 0], "payload_count": 1, "superbinary_bytes": 1000,
               "ranges": [{"tag": "ROSE", "metadata": [200, 30], "data": [400, 400]}]}

    @staticmethod
    def report(kind, direction, **fields):
        return {"event": kind, "direction": direction, "endpoint": 1, "asset": 7, **fields}

    def offer(self, kind, direction):
        return self.report(kind, direction, tag="untagged", flags=1, dynamic=False,
                           version=self.archive["version"], asset_bytes=1000, payload_count=1)

    def test_intersection_matches_echo_direction_and_exact_request(self):
        offer = self.offer("offer", "tx")
        echo = self.offer("offer-echo", "rx")
        pull = self.report("range-request", "rx", offset=390, requested=20)
        reply = self.report("range-response", "tx", offset=390, requested=20, actual=14, status=0)
        data = [offer, pull, echo, dict(pull, endpoint=2), pull,
                dict(reply, requested=21), reply, reply, self.report("rescind", "tx"), pull]
        results = list(progress(data, self.archive, 1))
        self.assertEqual([r["event"] for r in results],
                         ["stock-descriptor", "range-request", "range-response", "host-withdrew"])
        self.assertEqual([(r["relative_offset"], r["bytes"]) for r in results[1:3]], [(0, 10), (0, 4)])

    def test_reconnect_and_descriptor_mismatch_break_range_association(self):
        for boundary in [{"event": "reset"}, self.report("sync", "rx", endpoint=None),
                         self.report("endpoint-removed", "rx", endpoint=None, child=1),
                         dict(self.offer("offer-echo", "rx"), version=[8, 1, 34, 0])]:
            result = list(progress([self.offer("offer", "tx"), self.offer("offer-echo", "rx"),
                                    boundary, self.report("range-request", "rx", offset=410, requested=20)],
                                   self.archive, 1))
            self.assertNotIn("range-request", [r["event"] for r in result])

    def test_dynamic_offer_is_recorded_separately(self):
        result, = progress([self.report("offer", "rx", dynamic=True, tag="MTIC", asset_bytes=20)],
                           self.archive, 1)
        self.assertEqual(result["event"], "accessory-dynamic-offer")

    def test_scrubbed_daemon_and_jsonl_input(self):
        lines = ["other log line", "DEBUG calvados::rose: session started",
                 'INFO calvados::rose: event={"event":"other"}', '{"event":"reset"}']
        self.assertEqual(list(events(lines)), [{"event": "reset"}, {"event": "other"}, {"event": "reset"}])
