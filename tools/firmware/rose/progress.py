"""Locate ROSE range requests in redacted events from one complete session.

Accepts JSON lines from replay-rose or logger output from calvados::rose.
The offer descriptor matches the shape of the selected catalog archive.
The two stock 9B47 descriptors are identical; select the known source ZIP.
"""
import argparse
import json
import sys
from pathlib import Path

from package import CATALOG, inspect

# Bound incomplete traces without assuming a device-side window size.
MAX_PENDING = 256


def events(lines):
    for line in lines:
        if line.startswith("{"):
            yield json.loads(line)
        elif "calvados::rose:" in line:
            if " session started" in line:
                yield {"event": "reset"}
            elif " event=" in line:
                yield json.loads(line.partition(" event=")[2])
            else:
                # A malformed observation breaks continuity.
                yield {"event": "reset"}


def intersections(archive, offset, length):
    end = offset + length
    for row in archive["ranges"]:
        for area in ("metadata", "data"):
            start, size = row[area]
            lo, hi = max(start, offset), min(start + size, end)
            if lo < hi:
                yield row["tag"], area, lo - start, hi - lo


def progress(source, archive, endpoint):
    descriptor = dict(tag="untagged", flags=1, version=archive["version"],
                      asset_bytes=archive["superbinary_bytes"], payload_count=archive["payload_count"])
    asset = None
    pending = []
    ack = False
    for event in source:
        kind = event["event"]
        route = event.get("endpoint")
        if (kind == "reset" or (kind == "sync" and route in (None, endpoint))
                or (kind in ("endpoint-added", "endpoint-removed") and event["child"] == endpoint)):
            if asset is not None:
                yield {"event": "session-ended", "previous_asset": asset}
            asset = None
            pending.clear()
            ack = False
            continue
        if route != endpoint:
            continue
        tx = event["direction"] == "tx"
        matches = all(event.get(k) == v for k, v in descriptor.items())
        if kind == "offer" and tx:
            if matches or event["asset"] == asset:
                asset = event["asset"] if matches else None
                pending.clear()
                ack = False
                if matches:
                    yield {"event": "stock-descriptor", "asset": asset}
        elif kind == "offer" and not tx and event["dynamic"]:
            yield {"event": "accessory-dynamic-offer", "tag": event["tag"], "asset": event["asset"],
                   "bytes": event["asset_bytes"]}
        elif kind == "rescind" and tx and asset is not None and event["asset"] in (asset, 0xffff):
            yield {"event": "host-withdrew", "asset": asset}
            asset = None
            pending.clear()
            ack = False
        elif asset is not None and asset == event.get("asset"):
            if kind == "offer-echo" and not tx:
                ack = matches
                pending.clear()
            elif kind == "processing" and not tx:
                yield {"event": kind, "asset": asset, "outcome": event["outcome"], "reason": event["reason"]}
                if event["outcome"] in (1, 2, 3, 4):
                    asset = None
                    pending.clear()
                    ack = False
            elif ack and (kind, tx) in (("range-request", False), ("range-response", True)):
                key = event["offset"], event["requested"]
                if not tx:
                    # Several pulls can precede a reply. Identical retries
                    # each account for one response, in either reply order.
                    if len(pending) >= MAX_PENDING:
                        raise ValueError("too many unanswered stock range requests")
                    pending.append(key)
                    length = key[1]
                else:
                    if key not in pending:
                        continue
                    pending.remove(key)
                    if event["status"] != 0:
                        yield {"event": "range-error", "status": event["status"], "offset": key[0]}
                        continue
                    length = event["actual"]
                for tag, area, start, n in intersections(archive, key[0], length):
                    if tag == "ROSE":
                        yield {"event": kind, "tag": tag, "area": area, "relative_offset": start,
                               "bytes": n, "superbinary_offset": key[0]}


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("model", choices=CATALOG)
    parser.add_argument("archive", type=Path)
    parser.add_argument("endpoint", choices=("primary", "1", "2"))
    args = parser.parse_args()
    endpoint = None if args.endpoint == "primary" else int(args.endpoint)
    if (args.model == "A3122") != (endpoint == 1):
        parser.error("use endpoint 1 for the case, primary or 2 for the earbuds")
    archive, _, _ = inspect(args.model, args.archive)
    for result in progress(events(sys.stdin), archive, endpoint):
        print(json.dumps(result), flush=True)


if __name__ == "__main__":
    main()
