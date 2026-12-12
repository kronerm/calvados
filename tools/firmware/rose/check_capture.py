"""Integration check with a synthetic request carrying the stock public digests."""
import json
import struct
import subprocess
import sys
import tempfile
from pathlib import Path

from package import NAMES, inspect

HERE = Path(__file__).resolve().parent


def tlv(tag, value):
    return struct.pack(">II", tag, len(value)) + value


def request_asset(components, *, identity=None):
    asset_metadata = tlv(0x88B29102, b"\x00\x01")
    metadata = tlv(0x88B29101, b"ROSE") + tlv(0x88B29103, b"Rap")
    metadata += tlv(0x88B29108, b"synthetic-private-marker") if identity is None else identity
    for tag, name in NAMES.items():
        row = tlv(0x88B29111, tag) + tlv(0x88B29112, name.encode())
        row += (tlv(0x88B29113, components["Rap," + name]["Digest"]) +
                tlv(0x88B29114, b"\x00\x02") + tlv(0x88B29115, b"\x01\x00") +
                tlv(0x88B29116, b"\x01\x00") + tlv(0x88B29117, b"\x00\x01"))
        metadata += tlv(0x88B29110, row)
    size = 84 + len(asset_metadata) + len(metadata)
    header = struct.pack(">3I16x4I", 3, 44, size, 84, len(asset_metadata), 44, 40)
    return (header + struct.pack(">I4s4I4I", 40, b"IM4M", 0, 0, 0, 0,
                                 84 + len(asset_metadata), len(metadata), size, 0)
            + asset_metadata + metadata)


def fixture(content, endpoint, *, tag=bytes(4), before_offer=(), after_echo=()):
    messages = ["reset"]
    def append(direction, kind, body):
        message = struct.pack(">HHH", kind, len(body), len(messages)) + body
        if endpoint is not None:
            message = struct.pack(">4H", 0x1b, len(message) + 2, len(messages), endpoint) + message
        messages.append(direction + " " + message.hex())
    for frame in before_offer:
        append(*frame)
    descriptor = struct.pack(">4sHH16sIH", tag, 2, 9, bytes(16), len(content), 1)
    append("rx", 5, descriptor)
    append("tx", 13, descriptor)
    for frame in after_echo:
        append(*frame)
    for offset in range(0, len(content), 157):
        data = content[offset:offset+157]
        request = struct.pack(">HIH", 9, offset, len(data))
        append("tx", 6, request)
        append("rx", 7, b"\0\0" + request + struct.pack(">H", len(data)) + data)
    return messages


def check(binary, model, archive, endpoint):
    _, _, components = inspect(model, archive)
    content = request_asset(components)
    lines = fixture(content, endpoint)
    with tempfile.TemporaryDirectory() as tmp:
        path = Path(tmp) / "synthetic.trace"
        command = [sys.executable, "-B", HERE / "capture_request.py", binary, model, archive,
                   str(endpoint) if endpoint else "primary", "9", path]
        path.write_text("\n".join(lines) + "\n")
        result = subprocess.run(command, capture_output=True, check=True, timeout=15)
        inventory = json.loads(result.stdout)
        report = inventory["payload_metadata"]
        if (inventory["asset_metadata"].get("parent_asset_id") != 1
                or "parent_asset_id" in report
                or report.get("measured_components") != dict.fromkeys(components, True)
                or not report.get("declares_ROSE") or not report.get("declares_Rap")
                or b"synthetic-private" in result.stdout):
            raise ValueError("unexpected completed request inventory")
        path.write_text("\n".join(lines[:-1]) + "\n")
        short = subprocess.run(command, capture_output=True, timeout=15)
        if short.returncode == 0 or b"incomplete selected asset" not in short.stderr:
            raise ValueError("incomplete trace was not detected")
        print(model, "synthetic request reassembled and checked; incomplete trace rejected")


if __name__ == "__main__":
    binary, case, buds = map(Path, sys.argv[1:])
    check(binary, "A3122", case, 1)
    check(binary, "A3064", buds, None)
    check(binary, "A3064", buds, 2)
