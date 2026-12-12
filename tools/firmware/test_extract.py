import struct
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path


def superbinary(payloads):
    directory = bytearray()
    data = bytearray()
    data_offset = 44 + 40 * len(payloads)
    for tag, payload in payloads:
        directory.extend(struct.pack(">I4s24xII", 40, tag, data_offset + len(data), len(payload)))
        data.extend(payload)
    header = struct.pack(">11I", 3, 44, data_offset + len(data), 1, 0, 0, 0, 0, 0, 44, len(directory))
    return header + directory + data


class ExtractTest(unittest.TestCase):
    def test_invalid_directory_entry_stops_before_writing(self):
        image = bytearray(superbinary([(b"TMAP", b"sample")]))
        struct.pack_into(">I", image, 44, 0)
        with tempfile.TemporaryDirectory() as tmp:
            source = Path(tmp) / "firmware.uarp"
            out = Path(tmp) / "parts"
            source.write_bytes(image)
            result = subprocess.run(
                [sys.executable, "-I", Path(__file__).with_name("extract.py"), source, out],
                stdout=subprocess.DEVNULL, stderr=subprocess.PIPE, text=True, timeout=5, check=False,
            )
            self.assertNotEqual(result.returncode, 0)
            self.assertIn("invalid payload header length", result.stderr)
            self.assertFalse(out.exists())

    def test_interleaved_repeated_tags_keep_the_last_at_the_legacy_path(self):
        image = superbinary([
            (b"TMAP", b"first"), (b"CMAP", b"only"),
            (b"TMAP", b"second"), (b"TMAP", b"last"),
        ])
        with tempfile.TemporaryDirectory() as tmp:
            source = Path(tmp) / "firmware.uarp"
            out = Path(tmp) / "parts"
            source.write_bytes(image)
            command = [sys.executable, "-I", Path(__file__).with_name("extract.py"), source, out]
            for _ in range(2):
                result = subprocess.run(command, check=True, capture_output=True, text=True)
                self.assertEqual(result.stdout.splitlines(), ["TMAP 5", "CMAP 4", "TMAP 6", "TMAP 4"])
                files = {path.parent.name: path.read_bytes() for path in out.glob("*/payload.bin")}
                self.assertEqual(files, {
                    "TMAP.1": b"first", "TMAP.2": b"second", "TMAP": b"last", "CMAP": b"only",
                })


if __name__ == "__main__":
    unittest.main()
