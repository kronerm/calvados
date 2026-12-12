"""Inspect pinned 9B47 archives and local libtatsu input dictionaries offline."""
import argparse
import hashlib
import io
import json
import os
import plistlib
import shutil
import struct
import subprocess
import tempfile
import zipfile
from contextlib import ExitStack
from pathlib import Path

# Compressed byte count and SHA-256 from the respective Apple MobileAsset catalogs.
CATALOG = {
    "A3122": (12531641, "3ad0de779ca60540795e96388d29193ff7963be3f24b832d2cb711b2a5046201"),
    "A3064": (12531705, "cbfe1a82638fbc9a52f0f054b730bbc158fcf10745a68cb0dc705622ed1e9b2a"),
}
NAMES = {b"rkos": "RTKitOS", b"sbd1": "SoftwareBinaryDsp1", b"icnf": "RTKitIOConfig"}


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
        if row.keys() - range(0x88B29111, 0x88B29118) or row.get(0x88B29114) != b"\x00\x02":
            raise ValueError("unsupported stock ROSE measurement fields or hash")
        if (tag not in NAMES or tag not in entries or name != NAMES[tag].encode()
                or hashlib.sha384(entries[tag]).digest() != digest):
            raise ValueError("ROSE name or measurement mismatch")
        if tag in result:
            raise ValueError("duplicate ROSE measurement")
        result[tag] = digest
    if result.keys() != NAMES.keys():
        raise ValueError("incomplete set of ROSE measurements")
    return {"Rap," + NAMES[tag]: {"Digest": digest} for tag, digest in result.items()}


def archive_image(raw, model, build):
    """Follow the verified MobileAsset's bundle and image declarations."""
    with zipfile.ZipFile(io.BytesIO(raw)) as archive:
        if len(set(archive.namelist())) != len(archive.infolist()):
            raise ValueError("duplicate firmware archive member")

        def member(name, limit):
            entry = archive.getinfo(name)
            if entry.file_size > limit:
                raise ValueError("oversized firmware entry")
            # ZipExtFile.read() inflates a whole member in one allocation.
            # Read in chunks to keep the inflation buffer small for the image.
            with archive.open(entry) as stream, io.BytesIO() as data:
                shutil.copyfileobj(stream, data)
                return data.getvalue()

        def filename(value):
            if not isinstance(value, str) or value in ("", ".", "..") or any(c in value for c in "/\\\0"):
                raise ValueError("invalid firmware member name")
            return value

        info = plistlib.loads(member("Info.plist", 1 << 20), dict_type=UniqueKeys)
        asset = info["MobileAssetProperties"]
        bundle = filename(asset["FirmwareBundle"])
        prefix = f"AssetData/{bundle}/"
        inner = plistlib.loads(member(prefix + "Info.plist", 1 << 20), dict_type=UniqueKeys)
        if inner["CFBundleIdentifier"] != f"com.apple.accessory.updater.payload.{model}":
            raise ValueError("unexpected embedded firmware bundle")
        manifest = plistlib.loads(member(prefix + "BuildManifest.plist", 8 << 20), dict_type=UniqueKeys)
        image_entry = prefix + filename(inner["FirmwareImageFile"])
        image = member(image_entry, 256 << 20)
    if (info["CFBundleIdentifier"] != f"com.apple.MobileAsset.UARP.{model}"
            or type(asset["FormatVersion"]) is not int or asset["FormatVersion"] != 1
            or asset["DeviceName"] != model or asset["Build"] != build
            or manifest["ProductBuildVersion"] != build):
        raise ValueError("unexpected model or build")
    # The case's catalog version uses the SuperBinary encoding. The earbuds
    # report their version here as an AACP string packed into words.
    if model == "A3122":
        version = struct.unpack(">4I", span(image, 12, 16))
        declared = tuple(asset["FirmwareVersion" + field] for field in ("Major", "Minor", "Release", "Build"))
        if any(type(word) is not int for word in declared) or version != declared:
            raise ValueError("SuperBinary version differs from the verified build")
    return image_entry, image, manifest


def inspect(model, path):
    size, expected_hash = CATALOG[model]
    with path.open("rb") as stream:
        raw = stream.read(size + 1)
    if len(raw) != size or hashlib.sha256(raw).hexdigest() != expected_hash:
        raise ValueError(f"{model} archive does not match the catalog")
    image_entry, image, manifest = archive_image(raw, model, "9B47")
    inventory, components = inspect_image(image)
    identity, = manifest["BuildIdentities"]
    return {"model": model, "image_entry": image_entry, "archive_sha256": expected_hash, **inventory}, identity, components


def inspect_image(image):
    # The file includes bytes after the advertised SuperBinary. Payload ranges
    # refer to the advertised binary, independently of the trailing bytes.
    fmt, header_size, size = struct.unpack_from(">3I", image)
    if fmt != 3 or header_size != 44:
        raise ValueError("unexpected SuperBinary header")
    image = span(memoryview(image), 0, size)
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
            components = measurements(bytes(meta), entries)
            section["measured_sha384"] = {name: v["Digest"].hex() for name, v in components.items()}
        sections[tag] = section
    if components is None or "FTAB" not in sections:
        raise ValueError("missing ROSE or FTAB")
    return {"version": list(struct.unpack_from(">4I", image, 12)), "superbinary_bytes": size,
            "payload_count": len(ranges), "ranges": ranges, **sections}, components


def im4m_sections(blob, *, reply_template=False):
    """Return bounded, non-overlapping sections of a one-payload IM4M asset."""
    header = struct.unpack(">3I16x4I", span(blob, 0, 44))
    fmt, header_size, size, meta_at, meta_size, table_at, table_size = header
    if not (1 <= fmt <= 4 and header_size == 44 and size == len(blob)):
        raise ValueError("unexpected dynamic SuperBinary header")
    if table_size != 40:
        raise ValueError("expected one IM4M payload")
    row = struct.unpack(">I4s8I", span(blob, table_at, table_size))
    if row[:2] != (40, b"IM4M"):
        raise ValueError("expected IM4M payload")
    payload_at, payload_size, data_at, data_size = row[-4:]
    # The Rust reply builder can replace the ticket only in a v2/v3
    # contiguous template. Inventory may still describe other bounded layouts.
    end = payload_at + payload_size
    if reply_template and not (
            fmt in (2, 3) and table_at == 44 and (meta_at == 84 or (meta_size == 0 and meta_at == 0))
            and payload_at == 84 + meta_size and (data_at == end or (data_size == 0 and data_at == 0))
            and end + data_size == size):
        raise ValueError("unsupported IM4M reply template")
    end = 0
    for start, n in sorted([(0, header_size), (table_at, table_size), (meta_at, meta_size),
                            (payload_at, payload_size), (data_at, data_size)]):
        if start + n > size or (n and start < end):
            raise ValueError("overlapping or invalid IM4M sections")
        if n:
            end = start + n
    return span(blob, meta_at, meta_size), span(blob, payload_at, payload_size), data_size


def request_metadata(metadata, components):
    fields, matched, rows = {}, {}, {}
    for tag, value in tlvs(metadata):
        if tag != 0x88B29110:
            if tag in fields:
                raise ValueError("duplicate request field")
            fields[tag] = value
            continue
        row = unique(tlvs(value))
        if row.keys() - range(0x88B29111, 0x88B29118):
            raise ValueError("unsupported request measurement field")
        name = NAMES.get(row.get(0x88B29111))
        if name is None:
            raise ValueError("unrecognized ROSE component")
        key = "Rap," + name
        if key in matched:
            raise ValueError("duplicate request component")
        matched[key] = (row.get(0x88B29112) == name.encode() and
                        row.get(0x88B29113) == components[key]["Digest"])
        rows[key] = row
    return fields, matched, rows


def request_inventory(blob, components):
    """Report lengths and public comparisons without exposing device values."""
    asset, payload, data_size = im4m_sections(blob)

    def report(metadata):
        fields, matched, _ = request_metadata(metadata, components)
        result = {"field_sizes": {k: len(v) for k, v in fields.items()}, "measured_components": matched}
        if 0x88B29101 in fields:
            result["declares_ROSE"] = fields[0x88B29101] == b"ROSE"
        if 0x88B29103 in fields:
            result["declares_Rap"] = fields[0x88B29103] == b"Rap"
        parent = fields.get(0x88B29102, b"")
        if len(parent) == 2:
            result["parent_asset_id"] = int.from_bytes(parent, "big")
        return result

    return {"payload": "IM4M", "payload_bytes": data_size,
            "asset_metadata": report(asset), "payload_metadata": report(payload)}


def im4m_device_parameters(blob, components, parent):
    """Decode the supported ROSE request profile from a previously received body."""
    asset, payload, data_size = im4m_sections(blob, reply_template=True)
    fields, matches, rows = request_metadata(payload, components)
    common, common_matches, _ = request_metadata(asset, components)
    if (not 0 <= parent <= 0xffff or common.get(0x88B29102) != parent.to_bytes(2, "big")
            or fields.get(0x88B29101) != b"ROSE" or fields.get(0x88B29103) != b"Rap"):
        raise ValueError("IM4M component, prefix or parent mismatch")
    if matches != dict.fromkeys(components, True):
        raise ValueError("IM4M measurements do not identify the selected stock components")
    # These three four-byte fields were present in the successful A3122
    # exchange but were not parameters in the Rap request. A new field may
    # affect signing semantics; keep it visible to inventory, not the signer.
    observed_extra = {0x88B2910C, 0x88B2910E, 0x88B2910F}
    supported = {0x88B29101, *range(0x88B29103, 0x88B2910C), 0x88B29118} | observed_extra
    if (data_size or common_matches or set(common) != {0x88B29102} or fields.keys() - supported
            or any(len(fields[key]) != 4 for key in fields.keys() & observed_extra)):
        raise ValueError("unsupported IM4M request profile")
    ecid = fields.get(0x88B29106, b"")
    raw_nonce = fields.get(0x88B29107, b"")
    nonce_hash = fields.get(0x88B29108, b"")
    if (len(ecid) != 8 or not any(ecid) or len(raw_nonce) != 8 or not any(raw_nonce)
            or len(nonce_hash) != 32 or not any(nonce_hash)):
        raise ValueError("missing ECID, original nonce or nonce hash")
    # A3122 STFW substitutes these diagnostic words when the real boot nonce
    # is empty. Reject both wire and memory byte orders before asking Apple.
    if raw_nonce in (bytes.fromhex("1234567898765432"), bytes.fromhex("7856341232547698")):
        raise ValueError("diagnostic nonce is not a signing challenge")
    # CoreUARP's dynamic IM4M path submits NonceHash as Rap,Nonce. The short
    # raw nonce is checked above but is not the Tatsu request's nonce value.
    device = {"Rap,ECID": int.from_bytes(ecid, "big"), "Rap,Nonce": nonce_hash}
    # CoreUARP 25G76 stores these metadata integers as big-endian uint32.
    optional = {0x88B29104: "BoardID", 0x88B29105: "ChipID", 0x88B29109: "SecurityDomain",
                0x88B2910A: "SecurityMode", 0x88B2910B: "ProductionMode"}
    for tag, name in optional.items():
        if tag not in fields:
            continue
        raw = fields[tag]
        if len(raw) != 4:
            raise ValueError("invalid personalization integer width")
        value = int.from_bytes(raw, "big")
        if PARAMETERS[name] is bool:
            if value not in (0, 1):
                raise ValueError("invalid personalization boolean")
            value = bool(value)
        device["Rap," + name] = value
    if 0x88B29118 in fields:
        live = fields[0x88B29118]
        if len(live) != 1 or live[0] not in (0, 1):
            raise ValueError("invalid SocLiveNonce flag")
        device["Rap,SocLiveNonce"] = bool(live[0])
    manifest = {}
    for key, row in rows.items():
        if row.get(0x88B29114) != b"\x00\x02":
            raise ValueError("unsupported ROSE measurement hash")
        entry = {"Digest": components[key]["Digest"]}
        for tag, name, source in ((0x88B29115, "ESEC", "Rap,SecurityMode"),
                                  (0x88B29116, "EPRO", "Rap,ProductionMode")):
            if tag in row:
                if len(row[tag]) != 2 or source not in device:
                    raise ValueError("incomplete ROSE measurement mode")
                entry[name] = device[source]
        if 0x88B29117 in row:
            trusted = row[0x88B29117]
            if len(trusted) != 2 or int.from_bytes(trusted, "big") not in (0, 1):
                raise ValueError("invalid ROSE trusted flag")
            entry["Trusted"] = bool(int.from_bytes(trusted, "big"))
        manifest[key] = entry
    device["Manifest"] = manifest
    return device


# Plist types used by the Rose request inventory.
PARAMETERS = {
    "BoardID": int, "ChipID": int, "ECID": int, "Nonce": bytes, "NonceHash": bytes,
    "ProductionMode": bool, "SecurityDomain": int, "SecurityMode": bool,
    "SocLiveNonce": bool, "FdrRootCaDigest": bytes,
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


def prepare_rap(archive, device_file, builder, output, parent=None):
    """Prepare a private request from the pinned case ZIP and a decoded device plist."""
    _, _, components = inspect("A3122", archive)
    with device_file.open("rb") as stream:
        raw = stream.read(1024 * 1024 + 1)
    if len(raw) > 1024 * 1024:
        raise ValueError("parameter dictionary exceeds 1 MiB")
    if parent is not None:
        device = im4m_device_parameters(raw, components, parent)
    else:
        try:
            device = plistlib.loads(raw, dict_type=UniqueKeys)
        except Exception:
            # A plist parser can include the actual field value in its exception.
            raise ValueError("invalid device parameter dictionary") from None
    return build_rap_request(components, device, builder, output)


def _native_rap_request(components, device, builder, scratch=None):
    manifest = device.get("Manifest", components)
    if not isinstance(manifest, dict) or manifest.keys() != components.keys():
        raise ValueError("invalid ROSE request manifest")
    for key, entry in manifest.items():
        if (not isinstance(entry, dict) or entry.get("Digest") != components[key]["Digest"]
                or set(entry) - {"Digest", "ESEC", "EPRO", "Trusted"}
                or any(type(entry[name]) is not bool for name in ("ESEC", "EPRO", "Trusted")
                       if name in entry)
                or ("ESEC" in entry and entry["ESEC"] != device.get("Rap,SecurityMode"))
                or ("EPRO" in entry and entry["EPRO"] != device.get("Rap,ProductionMode"))):
            raise ValueError("invalid ROSE request measurement")
    fields = field_inventory(device)
    selected = {}
    for key, state in fields.items():
        if key == "Rap,NonceHash" or state == "absent":
            continue
        if state in ("wrong-type", "out-of-range") or state == {"bytes": 0}:
            raise ValueError("invalid device field")
        selected[key] = device[key]
    if not selected.get("Rap,ECID") or not selected.get("Rap,Nonce"):
        raise ValueError("a device ECID and nonce are required")

    # libplist needs a canonical binary encoding of bounded device integers.
    inputs = (("measurements.plist", plistlib.dumps(manifest)),
              ("device.bplist", plistlib.dumps(selected, fmt=plistlib.FMT_BINARY)))
    args = [builder.resolve(), "--device-request"]
    inherited = []
    with ExitStack() as stack:
        for name, data in inputs:
            if scratch is None:
                # The native reader checks for a seekable regular file. A Linux
                # memfd meets that contract without a named file on the host.
                stream = stack.enter_context(os.fdopen(os.memfd_create(name), "wb"))
                stream.write(data)
                stream.flush()
                inherited.append(stream.fileno())
                args.append(f"/proc/self/fd/{stream.fileno()}")
            else:
                path = scratch / name
                path.write_bytes(data)
                args.append(path)
        built = subprocess.run(args, pass_fds=tuple(inherited), capture_output=True, timeout=15)
    if built.returncode or not built.stdout:
        raise ValueError("native Rose builder failed")
    try:
        request = plistlib.loads(built.stdout, dict_type=UniqueKeys)
    except Exception:
        raise ValueError("native Rose builder returned an invalid plist") from None
    expected = manifest | selected
    if (not isinstance(request, dict) or request.get("@Rap,Ticket") is not True or
            {k: v for k, v in request.items() if k.startswith("Rap,")} != expected or
            any(type(request[k]) is not type(v) for k, v in selected.items()) or
            any(not isinstance(request.get(key), dict) or request[key].keys() != entry.keys() or
                any(type(request[key][name]) is not type(value) for name, value in entry.items())
                for key, entry in manifest.items())):
        raise ValueError("native request differs from the selected inputs")
    return built.stdout, sorted(selected)


def rap_request_bytes(components, device, builder):
    """Build a Rap request on Linux using anonymous file descriptors and pipes."""
    request, _ = _native_rap_request(components, device, builder)
    return request


def build_rap_request(components, device, builder, output):
    # Publish only a complete file, even if a concurrent run creates the destination.
    with tempfile.TemporaryDirectory(dir=output.parent) as tmp:
        scratch = Path(tmp)
        request, fields = _native_rap_request(components, device, builder, scratch)
        private = scratch / "request.plist"
        with open(os.open(private, os.O_CREAT | os.O_EXCL | os.O_WRONLY, 0o600), "wb") as stream:
            stream.write(request)
        os.link(private, output)
    return {"model": "A3122", "build": "9B47", "components": len(components),
            "device_fields": fields, "submitted": False}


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
    prepare.add_argument("device_input", type=Path, help="decoded Rap plist, or a received IM4M body with --im4m-parent")
    prepare.add_argument("--im4m-parent", type=int, help="expected parent firmware asset ID for a saved IM4M body")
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
        report = prepare_rap(args.archive, args.device_input, args.builder, args.output, args.im4m_parent)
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
