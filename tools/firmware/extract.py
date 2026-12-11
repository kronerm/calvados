"""Extract a UARP SuperBinary's payloads and their rkosftab entries.

    python3 -I extract.py firmware.uarp OUTDIR

Writes OUTDIR/<payload tag>/payload.bin and <entry tag>.bin alongside it
for rkosftab payloads. When a tag repeats, the last occurrence keeps this
path. Earlier occurrences use <tag>.1, <tag>.2, ... in directory order.
See docs/firmware.md for the formats.
"""
import struct
import sys
from collections import Counter
from pathlib import Path

FTAB_MAGIC = b"rkosftab"


def payloads(blob):
    """SuperBinary header (big-endian): payload headers at +36, each
    [length 4] [tag 4] … [offset 4] [size 4] at +32."""
    first, total = struct.unpack_from(">2I", blob, 36)
    end = first + total
    if end > len(blob):
        raise ValueError("payload directory extends past the image")
    at = first
    while at < end:
        length, tag = struct.unpack_from(">I4s", blob, at)
        if length < 40 or length > end - at:
            raise ValueError(f"invalid payload header length {length} at {at}")
        offset, size = struct.unpack_from(">2I", blob, at + 32)
        yield tag.decode("ascii", "replace"), blob[offset:offset + size]
        at += length


def entries(table):
    """rkosftab (little-endian): magic at +0x20, 16-byte entries from +0x30,
    [tag 4] [offset 4] [size 4] [pad 4]; empty entries (sbd2) are kept."""
    if table[0x20:0x28] != FTAB_MAGIC:
        return
    for at in range(0x30, len(table) - 15, 16):
        tag, offset, size, _ = struct.unpack_from("<4sIII", table, at)
        if not all(32 <= c < 127 for c in tag):
            return
        yield tag.decode(), table[offset:offset + size]


def main(uarp, out):
    directory = list(payloads(memoryview(Path(uarp).read_bytes())))
    totals = Counter(tag for tag, _ in directory)
    seen = Counter()
    root = Path(out)
    for tag, data in directory:
        seen[tag] += 1
        # Older extractions left the last payload at the unsuffixed path.
        name = tag if seen[tag] == totals[tag] else f"{tag}.{seen[tag]}"
        folder = root / name
        folder.mkdir(parents=True, exist_ok=True)
        (folder / "payload.bin").write_bytes(data)
        parts = [(t, d) for t, d in entries(data) if d]
        print(f"{tag} {len(data)}" + "".join(f"\n  {t} {len(d)}" for t, d in parts))
        for entry, part in parts:
            (folder / (entry + ".bin")).write_bytes(part)


if __name__ == "__main__":
    main(*sys.argv[1:3])
