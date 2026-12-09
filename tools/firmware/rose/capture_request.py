"""Inspect a complete accessory-originated dynamic asset in an existing UARP trace.

Run with a trusted local Calvados build. The Rust replay validates the wire
format. Only the chosen descriptor and corresponding incoming data responses
are retained in memory. The program opens no accessory or network transport.
"""
import argparse
import json
import subprocess
from pathlib import Path

from package import CATALOG, inspect, request_inventory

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
        if route != self.endpoint or event.get("asset") != self.asset:
            return

        incoming = event["direction"] == "rx"
        if incoming and kind == "offer":
            if self.descriptor is not None:
                raise ValueError("selected asset ID offered again; start a fresh trace")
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
        elif incoming and kind == "rescind":
            raise ValueError("accessory withdrew the selected asset")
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
    # Independent file positions keep each validated JSON event associated
    # with its exact original frame. No raw frames are copied to another file.
    if not path.is_file():
        raise ValueError("the offline replay requires a regular trace file")
    with path.open("rb") as source, path.open("rb") as frames:
        with subprocess.Popen([binary, "firmware", "replay-rose"], stdin=source,
                              stdout=subprocess.PIPE) as replay:
            try:
                for raw in iter(lambda: frames.readline(131100), b""):
                    if len(raw) >= 131100:
                        raise ValueError("oversized trace line")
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
                if replay.wait():
                    raise ValueError("Rust replay rejected the trace")
                raise ValueError(f"incomplete selected asset ({capture.covered} unique bytes)")
            finally:
                # The input may contain a long transfer after the chosen asset.
                # Stop the local replay even if it is blocked writing to its pipe.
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
    args = parser.parse_args()
    endpoint = None if args.endpoint == "primary" else int(args.endpoint)
    if (args.model == "A3122") != (endpoint == 1) or not 0 <= args.asset_id <= 65535:
        parser.error("select an endpoint consistent with the model and a 16-bit asset ID")
    _, _, components = inspect(args.model, args.archive)
    data = capture_file(args.calvados.resolve(), args.trace, Capture(endpoint, args.asset_id))
    print(json.dumps(request_inventory(data, components), indent=2, sort_keys=True))


if __name__ == "__main__":
    try:
        main()
    except (ValueError, OSError) as exc:
        raise SystemExit(str(exc)) from None
