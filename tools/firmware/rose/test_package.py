"""Small format and privacy regressions, runnable without Apple archives."""
import hashlib
import io
import json
import plistlib
import struct
import unittest
import zipfile

from package import NAMES, archive_image, field_inventory, measurements, span, summarize_table


def tlv(tag, value):
    return struct.pack(">II", tag, len(value)) + value


class MobileAssetLayout(unittest.TestCase):
    @staticmethod
    def archive(bundle="Case.acsw", filename="case-update.bin", release=47):
        # Put the image first in the ZIP and use a nondefault name at both levels.
        out = io.BytesIO()
        props = {"FormatVersion": 1, "DeviceName": "A3122", "Build": "9B47", "FirmwareBundle": bundle,
                 "FirmwareVersionMajor": 9, "FirmwareVersionMinor": 1,
                 "FirmwareVersionRelease": release, "FirmwareVersionBuild": 0}
        with zipfile.ZipFile(out, "w") as archive:
            base = "AssetData/Case.acsw/"
            archive.writestr(base + "case-update.bin", struct.pack(">12x4I", 9, 1, 47, 0))
            archive.writestr(base + "BuildManifest.plist", plistlib.dumps({"ProductBuildVersion": "9B47"}))
            archive.writestr(base + "Info.plist", plistlib.dumps({
                "CFBundleIdentifier": "com.apple.accessory.updater.payload.A3122",
                "FirmwareImageFile": filename}))
            archive.writestr("Info.plist", plistlib.dumps({
                "CFBundleIdentifier": "com.apple.MobileAsset.UARP.A3122", "MobileAssetProperties": props}))
        return out.getvalue()

    def test_follow_declared_bundle_and_image(self):
        path, image, _ = archive_image(self.archive(), "A3122", "9B47")
        self.assertEqual(path, "AssetData/Case.acsw/case-update.bin")
        self.assertEqual(struct.unpack_from(">4I", image, 12), (9, 1, 47, 0))

    def test_reject_inconsistent_case_version_and_paths(self):
        for changed in ({"release": 48}, {"bundle": "../Case.acsw"}, {"filename": "../case-update.bin"}):
            with self.subTest(changed=changed), self.assertRaises(ValueError):
                archive_image(self.archive(**changed), "A3122", "9B47")


class PublicMeasurements(unittest.TestCase):
    def setUp(self):
        self.parts = {tag: tag + b" fixture" for tag in NAMES}
        self.base = tlv(0x88B29100, struct.pack(">I", 1)) + tlv(0x88B29103, b"Rap")
        self.rows = [tlv(0x88B29110, tlv(0x88B29111, tag) +
                         tlv(0x88B29112, name.encode()) + tlv(0x88B29114, b"\0\x02") +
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

    def test_reject_unrecognized_digest_algorithm(self):
        rows = b"".join(self.rows).replace(tlv(0x88B29114, b"\0\x02"), tlv(0x88B29114, b"\0\x03"), 1)
        with self.assertRaisesRegex(ValueError, "measurement fields or hash"):
            measurements(self.base + rows, self.parts)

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
    def asset(meta, tag=b"IM4M", asset_meta=b""):
        size = 84 + len(asset_meta) + len(meta)
        header = struct.pack(">3I16x4I", 3, 44, size, 84 if asset_meta else 0,
                             len(asset_meta), 44, 40)
        row = struct.pack(">I4s4I4I", 40, tag, 0, 0, 0, 0, 84 + len(asset_meta), len(meta), size, 0)
        return header + row + asset_meta + meta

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

    def test_rap_decoding_uses_split_asset_and_payload_scopes(self):
        from package import im4m_device_parameters, im4m_sections, tlvs
        from check_capture import request_asset
        components = {"Rap," + name: {"Digest": hashlib.sha384(tag).digest()} for tag, name in NAMES.items()}
        # Reuse stock-shaped rows, then make the short wire nonce differ from
        # the 32-byte value submitted by CoreUARP in the Rap request.
        blob = request_asset(components)
        rows = b"".join(tlv(tag, value) for tag, value in tlvs(im4m_sections(blob)[1])
                        if tag in (0x88B29101, 0x88B29103, 0x88B29110))
        parent = tlv(0x88B29102, b"\x00\x01")
        ecid = tlv(0x88B29106, bytes.fromhex("0102030405060708"))
        nonce = tlv(0x88B29107, b"raw-case")
        hashed = tlv(0x88B29108, bytes(range(32)))
        security = tlv(0x88B2910A, b"\x00\x00\x00\x01")
        production = tlv(0x88B2910B, bytes(4))
        mode = security + production
        live = tlv(0x88B29118, b"\x00")
        identity = ecid + nonce + hashed + mode + live
        asset = self.asset(rows + identity, asset_meta=parent)
        expected_manifest = {key: value | {"ESEC": True, "EPRO": False, "Trusted": True}
                             for key, value in components.items()}
        expected = {"Rap,ECID": 0x0102030405060708, "Rap,Nonce": bytes(range(32)),
                    "Rap,SecurityMode": True, "Rap,ProductionMode": False,
                    "Rap,SocLiveNonce": False, "Manifest": expected_manifest}
        self.assertEqual(im4m_device_parameters(asset, components, 1), expected)
        # Stock A3122 requests use v2 with a zero offset for the empty data section.
        original_layout = bytearray(asset)
        struct.pack_into(">I", original_layout, 0, 2)
        struct.pack_into(">I", original_layout, 76, 0)
        self.assertEqual(im4m_device_parameters(bytes(original_layout), components, 1), expected)
        for extra in (ecid + hashed + mode, nonce + hashed + mode,
                      identity + nonce, ecid + tlv(0x88B29107, bytes(32)) + hashed + mode,
                      ecid + tlv(0x88B29107, bytes.fromhex("1234567898765432")) + hashed + mode,
                      ecid + tlv(0x88B29107, bytes.fromhex("7856341232547698")) + hashed + mode,
                      ecid + nonce + tlv(0x88B29108, bytes(31)) + mode,
                      ecid + nonce + tlv(0x88B29108, bytes(32)) + mode,
                      nonce + hashed + tlv(0x88B29106, b"x") + mode,
                      ecid + nonce + hashed + tlv(0x88B2910A, bytes([0, 0, 0, 2])) + production,
                      ecid + nonce + hashed + mode + tlv(0x88B29118, b"\x02"),
                      identity + live,
                      identity + tlv(0x88B2910C, b"x"),
                      identity + tlv(0x88B29ABC, bytes(4)),
                      identity + tlv(0x88B29125, b"variant"),
                      identity + tlv(0x88B29135, b"x")):
            with self.subTest(length=len(extra)), self.assertRaises(ValueError):
                im4m_device_parameters(self.asset(rows + extra, asset_meta=parent), components, 1)
        first = next(value for tag, value in tlvs(im4m_sections(blob)[1]) if tag == 0x88B29110)
        original = tlv(0x88B29110, first)
        for tag, bad in ((0x88B29114, b"\x00\x01"), (0x88B29115, b"\x01"),
                         (0x88B29116, b"\x01"), (0x88B29117, b"\x00\x02")):
            nested = b"".join(tlv(key, bad if key == tag else value)
                              for key, value in tlvs(first))
            malformed = rows.replace(original, tlv(0x88B29110, nested), 1)
            with self.subTest(nested_tag=tag), self.assertRaises(ValueError):
                im4m_device_parameters(self.asset(malformed + identity, asset_meta=parent), components, 1)
        # A missing presence marker omits that component attribute; Trusted
        # itself follows the nested boolean, including false.
        nested = b"".join(tlv(key, b"\x00\x00" if key == 0x88B29117 else value)
                          for key, value in tlvs(first) if key not in (0x88B29115, 0x88B29116))
        sparse = rows.replace(original, tlv(0x88B29110, nested), 1)
        decoded = im4m_device_parameters(self.asset(sparse + identity, asset_meta=parent), components, 1)
        component = decoded["Manifest"]["Rap,RTKitOS"]
        self.assertEqual(component, {"Digest": components["Rap,RTKitOS"]["Digest"], "Trusted": False})
        for asset_meta, payload in ((b"", rows + parent + identity),
                                    (parent, rows + parent + identity),
                                    (parent + parent, rows + identity),
                                    (tlv(0x88B29102, b"\x00\x02"), rows + identity),
                                    (parent + tlv(0x88B29104, bytes(4)), rows + identity)):
            with self.subTest(asset_metadata_bytes=len(asset_meta), payload_bytes=len(payload)):
                with self.assertRaises(ValueError):
                    im4m_device_parameters(self.asset(payload, asset_meta=asset_meta), components, 1)
        with self.assertRaises(ValueError):
            im4m_device_parameters(asset, components, 2)
        with self.assertRaises(ValueError):
            im4m_device_parameters(struct.pack(">I", 4) + asset[4:], components, 1)
        with self.assertRaises(ValueError):
            im4m_device_parameters(asset, components | {"Rap,RTKitOS": {"Digest": bytes(48)}}, 1)
        overlapped = bytearray(asset)
        struct.pack_into(">II", overlapped, 28, 84 + len(parent), 8)
        with self.assertRaises(ValueError):
            im4m_device_parameters(overlapped, components, 1)

    def test_reject_unrelated_or_incomplete_request(self):
        from package import request_inventory
        field = tlv(0x88B29101, b"ROSE")
        for data in [self.asset(field, b"MTIC"), self.asset(field)[:-1],
                     self.asset(field + field), self.asset(field[:-1])]:
            with self.assertRaises(ValueError):
                request_inventory(data, {})
