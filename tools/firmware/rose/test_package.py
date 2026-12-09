"""Small format and privacy regressions, runnable without Apple archives."""
import hashlib
import json
import struct
import unittest

from package import NAMES, field_inventory, measurements, span, summarize_table


def tlv(tag, value):
    return struct.pack(">II", tag, len(value)) + value


class PublicMeasurements(unittest.TestCase):
    def setUp(self):
        self.parts = {tag: tag + b" fixture" for tag in NAMES}
        self.base = tlv(0x88B29100, struct.pack(">I", 1)) + tlv(0x88B29103, b"Rap")
        self.rows = [tlv(0x88B29110, tlv(0x88B29111, tag) +
                         tlv(0x88B29112, name.encode()) +
                         tlv(0x88B29113, hashlib.sha384(self.parts[tag]).digest()))
                     for tag, name in NAMES.items()]

    def test_digest_bound_to_component(self):
        metadata = self.base + b"".join(self.rows)
        self.assertEqual(len(measurements(metadata, self.parts)), 3)
        self.parts[b"icnf"] = b"changed"
        with self.assertRaises(ValueError):
            measurements(metadata, self.parts)

    def test_reject_incomplete_duplicate_and_truncated_measurements(self):
        for rows in [self.rows[:-1], self.rows + self.rows[:1], [self.rows[0][:-1]]]:
            with self.subTest(count=len(rows)), self.assertRaises(ValueError):
                measurements(self.base + b"".join(rows), self.parts)

    def test_missing_table_bytes(self):
        with self.assertRaises(ValueError):
            span(b"", 1, 0)
        with self.assertRaises(ValueError):
            summarize_table(bytes(32) + b"rkosftab" + struct.pack("<II", 5, 0))

    def test_device_fields_are_not_disclosed_or_coerced(self):
        report = field_inventory({"Rap,ECID": True, "Rap,BoardID": -1, "Rap,NonceHash": b"private",
                                  "Rap,ProductionMode": False, "Unknown": "other-private"})
        self.assertEqual(report["Rap,ECID"], "wrong-type")
        self.assertEqual(report["Rap,BoardID"], "out-of-range")
        self.assertEqual(report["Rap,NonceHash"], {"bytes": 7})
        self.assertEqual(report["Rap,Nonce"], "absent")
        self.assertEqual(report["Rap,ProductionMode"], "present")
        self.assertNotIn("private", json.dumps(report))


class LocalRequest(unittest.TestCase):
    @staticmethod
    def asset(meta, tag=b"IM4M"):
        size = 84 + len(meta)
        header = struct.pack(">3I16x4I", 3, 44, size, 0, 0, 44, 40)
        row = struct.pack(">I4s4I4I", 40, tag, 0, 0, 0, 0, 84, len(meta), size, 0)
        return header + row + meta

    def test_only_public_comparisons_and_lengths_escape(self):
        from package import request_inventory
        digest = hashlib.sha384(b"synthetic component").digest()
        row = tlv(0x88B29111, b"icnf") + tlv(0x88B29112, b"RTKitIOConfig") + tlv(0x88B29113, digest)
        meta = (tlv(0x88B29101, b"ROSE") + tlv(0x88B29103, b"Rap") +
                tlv(0x88B29102, b"\x00\x01") + tlv(0x88B29108, b"private-marker") + tlv(0x88B29110, row))
        key = "Rap,RTKitIOConfig"
        data = self.asset(meta)
        for expected, matches in [(digest, True), (bytes(48), False)]:
            report = request_inventory(data, {key: {"Digest": expected}})
            block = report["payload_metadata"]
            self.assertTrue(block["declares_ROSE"] and block["declares_Rap"])
            self.assertEqual(block["parent_asset_id"], 1)
            self.assertEqual(block["measured_components"][key], matches)
            self.assertNotIn("private-marker", json.dumps(report))

    def test_rap_decoding_uses_the_nonce_and_the_selected_payload_scope(self):
        from package import im4m_device_parameters, tlvs
        from check_capture import request_asset
        components = {"Rap," + name: {"Digest": hashlib.sha384(tag).digest()} for tag, name in NAMES.items()}
        # Reuse the stock-shaped measurement rows; replace the test identity
        # explicitly so the raw challenge and its hash cannot be interchanged.
        blob = request_asset(components)
        rows = b"".join(tlv(tag, value) for tag, value in tlvs(blob[84:])
                        if tag in (0x88B29101, 0x88B29102, 0x88B29103, 0x88B29110))
        ecid = tlv(0x88B29106, bytes.fromhex("0102030405060708"))
        nonce = tlv(0x88B29107, b"raw-challenge")
        hashed = tlv(0x88B29108, b"different-digest")
        mode = tlv(0x88B2910B, bytes(4))
        asset = self.asset(rows + ecid + nonce + hashed + mode)
        expected = {"Rap,ECID": 0x0102030405060708, "Rap,Nonce": b"raw-challenge", "Rap,ProductionMode": False}
        self.assertEqual(im4m_device_parameters(asset, components, 1), expected)
        for extra in (ecid + hashed, nonce, ecid + nonce + nonce, ecid + tlv(0x88B29107, bytes(32)),
                      nonce + tlv(0x88B29106, b"x"), ecid + nonce + tlv(0x88B2910A, bytes([0, 0, 0, 2])),
                      ecid + nonce + tlv(0x88B29125, b"variant"), ecid + nonce + tlv(0x88B29135, b"x")):
            with self.subTest(length=len(extra)), self.assertRaises(ValueError):
                im4m_device_parameters(self.asset(rows + extra), components, 1)
        with self.assertRaises(ValueError):
            im4m_device_parameters(asset, components, 2)
        with self.assertRaises(ValueError):
            im4m_device_parameters(asset, components | {"Rap,RTKitOS": {"Digest": bytes(48)}}, 1)
        overlapped = bytearray(asset)
        struct.pack_into(">II", overlapped, 28, 84, 8)
        with self.assertRaises(ValueError):
            im4m_device_parameters(overlapped, components, 1)

    def test_reject_unrelated_or_incomplete_request(self):
        from package import request_inventory
        field = tlv(0x88B29101, b"ROSE")
        for data in [self.asset(field, b"MTIC"), self.asset(field)[:-1],
                     self.asset(field + field), self.asset(field[:-1])]:
            with self.assertRaises(ValueError):
                request_inventory(data, {})
