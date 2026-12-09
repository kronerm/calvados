"""Inspect a complete accessory-originated dynamic asset in an existing UARP trace.

Run with a trusted local Calvados build. The Rust replay validates the wire
format. Only the chosen descriptor and corresponding incoming data responses
are retained in memory. The program opens no accessory or network transport.
"""
import argparse
import json
import os
import stat
import subprocess
from pathlib import Path

from package import CATALOG, build_rap_request, im4m_device_parameters, inspect, request_inventory

MAX_BYTES = 1 << 20


class Capture:
    def __init__(self, endpoint, asset):
        self.endpoint = endpoint
        self.asset = asset
        self.descriptor = None
        self.pending = None
        self.acked = False
        self.covered = 0

    def observe(self, event, wire):
        kind = event["event"]
        route = event.get("endpoint")
        if (kind == "reset" or (kind == "sync" and route in (None, self.endpoint))
                or (kind in ("endpoint-added", "endpoint-removed") and event["child"] == self.endpoint)):
            if self.descriptor is not None:
                raise ValueError("session ended during the selected asset")
            return
        if route != self.endpoint:
            return
        incoming = event.get("direction") == "rx"
        asset = event.get("asset")
        if self.descriptor is not None and incoming and kind == "rescind" and asset in (self.asset, 0xffff):
            raise ValueError("accessory withdrew the selected asset")
        if asset != self.asset:
            return
        if incoming and kind == "offer":
            if self.descriptor is not None:
                if self.descriptor != wire[-30:]:
                    raise ValueError("selected asset ID reused with a different descriptor")
                return  # A repeated offer preserves all previously received ranges.
            # Metrics, crash logs and ordinary firmware have other purposes.
            # The offer tag can differ from the IM4M payload tag inside.
            descriptor = wire[-30:]
            if not event["dynamic"] or descriptor[:4] in (b"MTIC", b"LOGS", b"CRSH"):
                return
            size = event["asset_bytes"]
            if event["payload_count"] != 1 or not 84 <= size <= MAX_BYTES:
                raise ValueError("unsupported diagnostic asset size or payload count")
            self.descriptor = descriptor
            self.data = bytearray(size)
            self.seen = bytearray(size)
        elif self.descriptor is None:
            return
        elif not incoming and kind == "offer-echo":
            if wire[-30:] != self.descriptor:
                raise ValueError("descriptor echo differs from the selected offer")
            self.acked = True
        elif self.acked and not incoming and kind == "range-request":
            self.pending = event["offset"], event["requested"]
        elif self.acked and incoming and kind == "range-response":
            offset, requested = event["offset"], event["requested"]
            if self.pending != (offset, requested):
                return
            self.pending = None
            if event["status"] != 0:
                raise ValueError("accessory reported a range error")
            n = event["actual"]
            if offset + n > len(self.data):
                raise ValueError("response outside the offered asset")
            if n == 0:
                return
            # The validated response ends with exactly 'actual' bytes,
            # including inside a validated downstream relay envelope.
            chunk = wire[-n:]
            seen = self.seen[offset:offset + n]
            if any(seen):
                original = self.data[offset:offset + n]
                if any(old != new for old, new, known in zip(original, chunk, seen) if known):
                    raise ValueError("conflicting retry of a previously observed range")
            self.data[offset:offset + n] = chunk
            self.seen[offset:offset + n] = b"\1" * n
            self.covered += seen.count(0)
            if self.covered == len(self.data):
                return bytes(self.data)


def capture_file(binary, path, capture):
    # Give the decoder precisely the bytes used for reconstruction. Opening
    # the path twice could pair a validated event with a different frame.
    with open(os.open(path, os.O_RDONLY | os.O_NONBLOCK), "rb") as frames:
        if not stat.S_ISREG(os.fstat(frames.fileno()).st_mode):
            raise ValueError("the offline replay requires a regular trace file")
        with subprocess.Popen([binary, "firmware", "replay-rose"], stdin=subprocess.PIPE,
                              stdout=subprocess.PIPE) as replay:
            try:
                for raw in iter(lambda: frames.readline(131100), b""):
                    if len(raw) >= 131100:
                        raise ValueError("oversized trace line")
                    replay.stdin.write(raw if raw.endswith(b"\n") else raw + b"\n")
                    replay.stdin.flush()
                    line = raw.strip()
                    if not line or line.startswith(b"#"):
                        continue
                    result = replay.stdout.readline()
                    if not result:
                        raise ValueError("Rust replay stopped before the end of the trace")
                    event = json.loads(result)
                    wire = b"" if line == b"reset" else bytes.fromhex(line.split(b" ", 1)[1].decode("ascii"))
                    complete = capture.observe(event, wire)
                    if complete is not None:
                        return complete
                replay.stdin.close()
                if replay.wait():
                    raise ValueError("Rust replay rejected the trace")
                raise ValueError(f"incomplete selected asset ({capture.covered} unique bytes)")
            finally:
                # The caller only needs frames up to the completed body.
                if replay.poll() is None:
                    replay.terminate()


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("calvados", type=Path)
    parser.add_argument("model", choices=CATALOG)
    parser.add_argument("archive", type=Path)
    parser.add_argument("endpoint", choices=("primary", "1", "2"))
    parser.add_argument("asset_id", type=int)
    parser.add_argument("trace", type=Path)
    parser.add_argument("--prepare-rap", type=Path, metavar="OUTPUT", help="create a private offline TSS request")
    parser.add_argument("--builder", type=Path, help="trusted local Rose builder for --prepare-rap")
    parser.add_argument("--parent-asset", type=int, help="firmware asset ID in the selected session")
    args = parser.parse_args()
    endpoint = None if args.endpoint == "primary" else int(args.endpoint)
    if (args.model == "A3122") != (endpoint == 1) or not 0 <= args.asset_id <= 65535:
        parser.error("select an endpoint consistent with the model and a 16-bit asset ID")
    if any(v is not None for v in (args.prepare_rap, args.builder, args.parent_asset)):
        if (endpoint != 1 or args.prepare_rap is None or args.builder is None
                or args.parent_asset is None or not 0 <= args.parent_asset <= 0xffff):
            parser.error("--prepare-rap requires the case route, --builder and a 16-bit --parent-asset")
    _, _, components = inspect(args.model, args.archive)
    data = capture_file(args.calvados.resolve(), args.trace, Capture(endpoint, args.asset_id))
    if args.prepare_rap is None:
        report = request_inventory(data, components)
    else:
        device = im4m_device_parameters(data, components, args.parent_asset)
        report = build_rap_request(components, device, args.builder, args.prepare_rap)
    print(json.dumps(report, indent=2, sort_keys=True))


if __name__ == "__main__":
    try:
        main()
    except (ValueError, OSError, subprocess.TimeoutExpired) as exc:
        raise SystemExit(str(exc)) from None
