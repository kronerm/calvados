"""Inspect pinned 9B47 archives and local libtatsu input dictionaries offline."""
import argparse
import hashlib
import io
import json
import os
import plistlib
import struct
import subprocess
import tempfile
import zipfile
from pathlib import Path

# Compressed byte count and SHA-256 from the respective Apple MobileAsset catalogs.
CATALOG = {
    "A3122": (12531641, "3ad0de779ca60540795e96388d29193ff7963be3f24b832d2cb711b2a5046201"),
    "A3064": (12531705, "cbfe1a82638fbc9a52f0f054b730bbc158fcf10745a68cb0dc705622ed1e9b2a"),
}
NAMES = {b"rkos": "RTKitOS", b"sbd1": "SoftwareBinaryDsp1", b"icnf": "RTKitIOConfig"}
PREFIX = "AssetData/Firmware.acsw/"


def span(data, offset, size):
    if offset + size > len(data):
        raise ValueError("range outside parent structure")
    return data[offset:offset + size]


def tlvs(data):
    pos = 0
    while pos < len(data):
        tag, size = struct.unpack(">II", span(data, pos, 8))
        yield tag, span(data, pos + 8, size)
        pos += 8 + size


def unique(pairs):
    result = {}
    for key, value in pairs:
        if key in result:
            raise ValueError("duplicate table key")
        result[key] = value
    return result


def summarize_table(payload):
    if span(payload, 32, 8) != b"rkosftab":
        raise ValueError("unexpected firmware table magic")
    ticket_offset, ticket_size = struct.unpack_from("<II", payload, 16)
    span(payload, ticket_offset, ticket_size)
    count, = struct.unpack_from("<I", payload, 40)
    directory = span(payload, 48, count * 16)
    entries = unique((tag, span(payload, offset, size))
                     for tag, offset, size, _ in struct.iter_unpack("<4sIII", directory))
    summary = {"bytes": len(payload), "sha256": hashlib.sha256(payload).hexdigest(),
               "ticket_offset": ticket_offset, "ticket_bytes": ticket_size}
    return summary, entries


def measurements(metadata, entries):
    fields = list(tlvs(metadata))
    if [v for k, v in fields if k == 0x88B29100] != [struct.pack(">I", 1)]:
        raise ValueError("unexpected personalization flag")
    if [v for k, v in fields if k == 0x88B29103] != [b"Rap"]:
        raise ValueError("unexpected manifest prefix")
    result = {}
    for key, value in fields:
        if key != 0x88B29110:
            continue
        row = unique(tlvs(value))
        tag, name, digest = row[0x88B29111], row[0x88B29112], row[0x88B29113]
        if (tag not in NAMES or tag not in entries or name != NAMES[tag].encode()
                or hashlib.sha384(entries[tag]).digest() != digest):
            raise ValueError("ROSE name or measurement mismatch")
        if tag in result:
            raise ValueError("duplicate ROSE measurement")
        result[tag] = digest
    if result.keys() != NAMES.keys():
        raise ValueError("incomplete set of ROSE measurements")
    return {"Rap," + NAMES[tag]: {"Digest": digest} for tag, digest in result.items()}


def inspect(model, path):
    size, expected_hash = CATALOG[model]
    with path.open("rb") as stream:
        raw = stream.read(size + 1)
    if len(raw) != size or hashlib.sha256(raw).hexdigest() != expected_hash:
        raise ValueError(f"{model} archive does not match the catalog")
    with zipfile.ZipFile(io.BytesIO(raw)) as archive:
        manifest = plistlib.loads(archive.read(PREFIX + "BuildManifest.plist"))
        image = archive.read(PREFIX + "firmware.uarp")
    if manifest["ProductBuildVersion"] != "9B47":
        raise ValueError("unexpected build")
    # The file includes bytes after the advertised SuperBinary. Payload ranges
    # refer to the advertised binary, independently of the trailing bytes.
    fmt, header_size, size = struct.unpack_from(">3I", image)
    if fmt != 3 or header_size != 44:
        raise ValueError("unexpected SuperBinary header")
    image = span(image, 0, size)
    table_at, table_size = struct.unpack_from(">II", image, 36)
    sections = {}
    ranges = []
    components = None
    for row in struct.iter_unpack(">I4s8I", span(image, table_at, table_size)):
        length, fourcc = row[:2]
        if length != 40:
            raise ValueError("unexpected payload header size")
        meta_at, meta_size, data_at, data_size = row[-4:]
        ranges.append({"tag": fourcc.decode("ascii"), "metadata": [meta_at, meta_size],
                       "data": [data_at, data_size]})
        if fourcc not in (b"ROSE", b"FTAB"):
            continue
        tag = fourcc.decode()
        if tag in sections:
            raise ValueError("duplicate payload")
        meta = span(image, meta_at, meta_size)
        payload = span(image, data_at, data_size)
        section, entries = summarize_table(payload)
        section.update(data_offset=data_at, metadata_offset=meta_at, metadata_bytes=meta_size,
                       metadata_sha256=hashlib.sha256(meta).hexdigest())
        if tag == "ROSE":
            count, = struct.unpack_from("<I", payload, 40)
            end = 48 + 16 * count
            section["table_header_bytes"] = 48
            section["table_end"] = end
            section["entries"] = {name.decode("ascii"): {"offset": off, "bytes": n}
                                  for name, off, n, _ in struct.iter_unpack("<4sIII", payload[48:end])}
            components = measurements(meta, entries)
            section["measured_sha384"] = {name: v["Digest"].hex() for name, v in components.items()}
        sections[tag] = section
    if components is None or "FTAB" not in sections:
        raise ValueError("missing ROSE or FTAB")
    identity, = manifest["BuildIdentities"]
    return {"model": model, "archive_sha256": expected_hash, "version": list(struct.unpack_from(">4I", image, 12)),
            "superbinary_bytes": size, "payload_count": len(ranges), "ranges": ranges, **sections}, identity, components


def request_inventory(blob, components):
    """Describe a locally supplied request asset. Only lengths and comparisons
    with public package data leave this function. A matching digest does not
    authenticate the file or establish which accessory supplied it.
    """
    header = struct.unpack(">3I16x4I", span(blob, 0, 44))
    fmt, header_size, size, meta_at, meta_size, table_at, table_size = header
    if not (1 <= fmt <= 4 and header_size == 44 and size == len(blob)):
        raise ValueError("unexpected dynamic SuperBinary header")
    if table_size != 40:
        raise ValueError("expected one IM4M payload")
    row = struct.unpack(">I4s8I", span(blob, table_at, table_size))
    if row[:2] != (40, b"IM4M"):
        raise ValueError("expected IM4M payload")
    payload_meta, payload_meta_size, data_at, data_size = row[-4:]
    span(blob, data_at, data_size)

    def metadata_report(offset, size):
        fields, matched = {}, {}
        report = {"field_sizes": fields, "measured_components": matched}
        for tag, value in tlvs(span(blob, offset, size)):
            if tag != 0x88B29110 and tag in fields:
                raise ValueError("duplicate request field")
            if tag == 0x88B29110:
                row = unique(tlvs(value))
                name = NAMES.get(row.get(0x88B29111))
                if name is None:
                    raise ValueError("unrecognized ROSE component")
                key = "Rap," + name
                if key in matched:
                    raise ValueError("duplicate request component")
                matched[key] = (row.get(0x88B29112) == name.encode() and
                                row.get(0x88B29113) == components[key]["Digest"])
            else:
                fields[tag] = len(value)
            if tag == 0x88B29101:
                report["declares_ROSE"] = value == b"ROSE"
            elif tag == 0x88B29103:
                report["declares_Rap"] = value == b"Rap"
            elif tag == 0x88B29102 and len(value) == 2:
                report["parent_asset_id"] = int.from_bytes(value, "big")
        return report

    return {"payload": "IM4M", "payload_bytes": data_size,
            "asset_metadata": metadata_report(meta_at, meta_size),
            "payload_metadata": metadata_report(payload_meta, payload_meta_size)}


# A type inventory of the fields copied by libtatsu's Rose-specific builder.
# NonceHash is reported independently if present. It cannot stand in for Nonce.
PARAMETERS = {
    "BoardID": int, "ChipID": int, "ECID": int, "Nonce": bytes, "NonceHash": bytes,
    "ProductionMode": bool, "SecurityDomain": int, "SecurityMode": bool, "FdrRootCaDigest": bytes,
}


def field_inventory(parameters):
    if not isinstance(parameters, dict):
        raise ValueError("expected a top-level Rap parameter dictionary")
    report = {}
    for name, expected in PARAMETERS.items():
        key = "Rap," + name
        if key not in parameters:
            report[key] = "absent"
            continue
        value = parameters[key]
        if type(value) is not expected:
            report[key] = "wrong-type"
        elif expected is int and not 0 <= value < 2**64:
            report[key] = "out-of-range"
        elif expected is bytes:
            report[key] = {"bytes": len(value)}
        else:
            report[key] = "present"
    return report


class UniqueKeys(dict):
    """plistlib uses this factory for both XML and binary dictionaries."""
    def __setitem__(self, key, value):
        if key in self:
            raise ValueError("duplicate plist key")
        super().__setitem__(key, value)


def prepare_rap(archive, device_file, builder, output):
    """Prepare a private request from the pinned case ZIP and a decoded device plist."""
    _, _, components = inspect("A3122", archive)
    with device_file.open("rb") as stream:
        raw = stream.read(1024 * 1024 + 1)
    if len(raw) > 1024 * 1024:
        raise ValueError("parameter dictionary exceeds 1 MiB")
    try:
        device = plistlib.loads(raw, dict_type=UniqueKeys)
        fields = field_inventory(device)
    except Exception as exc:
        # A plist parser can include the actual field value in its exception.
        raise ValueError("invalid device parameter dictionary") from exc
    selected = {}
    for key, state in fields.items():
        if key == "Rap,NonceHash" or state == "absent":
            continue
        if state in ("wrong-type", "out-of-range") or state == {"bytes": 0}:
            raise ValueError("invalid device field")
        selected[key] = device[key]
    if not selected.get("Rap,ECID") or not selected.get("Rap,Nonce"):
        raise ValueError("a device ECID and nonce are required")

    # Canonicalize bounded integers before letting libplist read the values.
    # Publish only a complete file. Linking never replaces an existing request,
    # even if another run creates the destination while the builder is running.
    with tempfile.TemporaryDirectory(dir=output.parent) as tmp:
        tmp = Path(tmp)
        measurements = tmp / "measurements.plist"
        params = tmp / "device.bplist"
        measurements.write_bytes(plistlib.dumps(components))
        params.write_bytes(plistlib.dumps(selected, fmt=plistlib.FMT_BINARY))
        built = subprocess.run([builder.resolve(), "--device-request", measurements, params],
                               capture_output=True, timeout=15)
        if built.returncode or not built.stdout:
            raise ValueError("native Rose builder failed")
        request = plistlib.loads(built.stdout)
        if (request.get("@Rap,Ticket") is not True or
                {k: v for k, v in request.items() if k.startswith("Rap,")} != components | selected):
            raise ValueError("native request differs from the selected inputs")
        private = tmp / "request.plist"
        with open(os.open(private, os.O_CREAT | os.O_EXCL | os.O_WRONLY, 0o600), "wb") as stream:
            stream.write(built.stdout)
        os.link(private, output)
    return {"model": "A3122", "build": "9B47", "components": len(components),
            "device_fields": sorted(selected), "submitted": False}


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    commands = parser.add_subparsers(dest="action", required=True)
    compare = commands.add_parser("compare", help="compare the case and earbud archives")
    compare.add_argument("case_zip", type=Path)
    compare.add_argument("buds_zip", type=Path)
    export = commands.add_parser("builder-inputs", help="write public inputs for the native builder")
    export.add_argument("model", choices=CATALOG)
    export.add_argument("archive", type=Path)
    export.add_argument("new_directory", type=Path)
    request = commands.add_parser("request-asset", help="inspect an existing local IM4M request SuperBinary")
    request.add_argument("model", choices=CATALOG)
    request.add_argument("archive", type=Path)
    request.add_argument("asset", type=Path)
    fields = commands.add_parser("fields", help="inventory a local Rap parameter dictionary without printing values")
    fields.add_argument("plist", type=Path)
    prepare = commands.add_parser("prepare-rap", help="build a private A3122 9B47 TSS request offline")
    prepare.add_argument("archive", type=Path)
    prepare.add_argument("device_plist", type=Path)
    prepare.add_argument("output", type=Path, help="new file, mode 0600")
    prepare.add_argument("--builder", type=Path, required=True, help="trusted local Rose builder")
    args = parser.parse_args()
    if args.action == "compare":
        case = inspect("A3122", args.case_zip)[0]
        buds = inspect("A3064", args.buds_zip)[0]
        report = {"case": case, "buds": buds,
                  "identical_payload": {tag: case[tag]["sha256"] == buds[tag]["sha256"]
                                        for tag in ("ROSE", "FTAB")}}
    elif args.action == "builder-inputs":
        _, identity, components = inspect(args.model, args.archive)
        # Requiring a new directory avoids mixing inputs from an older run.
        args.new_directory.mkdir()
        for name, obj in (("apple-identity", identity), ("measured-components", components)):
            (args.new_directory / (name + ".plist")).write_bytes(plistlib.dumps(obj))
        report = {"model": args.model, "components": sorted(components)}
    elif args.action == "prepare-rap":
        report = prepare_rap(args.archive, args.device_plist, args.builder, args.output)
    elif args.action == "request-asset":
        _, _, components = inspect(args.model, args.archive)
        with args.asset.open("rb") as stream:
            raw = stream.read(1024 * 1024 + 1)
        if len(raw) > 1024 * 1024:
            raise ValueError("request exceeds the offline inspection limit")
        report = request_inventory(raw, components)
    else:
        with args.plist.open("rb") as stream:
            raw = stream.read(1024 * 1024 + 1)
        if len(raw) > 1024 * 1024:
            raise ValueError("parameter dictionary exceeds 1 MiB")
        report = field_inventory(plistlib.loads(raw))
    print(json.dumps(report, indent=2, sort_keys=True))


if __name__ == "__main__":
    try:
        main()
    except (OSError, ValueError, KeyError, struct.error, zipfile.BadZipFile, plistlib.InvalidFileException, subprocess.TimeoutExpired) as exc:
        raise SystemExit(f"inspection failed ({type(exc).__name__}): check input format and catalog") from None
