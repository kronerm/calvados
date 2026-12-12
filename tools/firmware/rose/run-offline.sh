#!/bin/sh
# Use cached Rust dependencies and the two unmodified stock archives. This
# suite uses file replays and a daemon-hook test with local IPC and loopback TLS.
set -eu
if [ "$#" -ne 2 ]; then
    echo "usage: $0 A3122-9B47.zip A3064-9B47.zip" >&2
    exit 2
fi
case_zip=$(realpath "$1")
buds_zip=$(realpath "$2")
here=$(CDPATH='' cd -- "$(dirname -- "$0")" && pwd)
cd "$here/../../.."
scratch=$(mktemp -d)
trap 'rm -rf -- "$scratch"' EXIT
export CARGO_NET_OFFLINE=true
python3 -B -m unittest discover -s "$here/.." -p test_extract.py -v
python3 -B -m unittest discover -s "$here" -v
python3 -B "$here/package.py" compare "$case_zip" "$buds_zip"
if python3 -B "$here/package.py" compare "$buds_zip" "$case_zip" >/dev/null 2>&1; then
    echo "swapped archives unexpectedly accepted" >&2
    exit 1
fi
cc -std=c17 -O2 -Wall -Wextra -Werror "$here/check_rose_builder.c" -o "$scratch/builder" \
    $(pkg-config --cflags --libs libtatsu-1.0 libplist-2.0)
for model in A3122 A3064; do
    archive=$case_zip
    if [ "$model" = A3064 ]; then archive=$buds_zip; fi
    python3 -B "$here/package.py" builder-inputs "$model" "$archive" "$scratch/$model"
    python3 -B "$here/check_native.py" "$scratch/builder" "$scratch/$model"
done
cargo test --locked --offline --workspace
# The daemon_* tests need the local TLS worker created by check_daemon_session.py.
A3122_9B47_ZIP=$case_zip A3064_9B47_ZIP=$buds_zip cargo test --locked --offline \
    -p linux --bin calvados rap_session::integration:: -- --ignored --skip rap_session::integration::daemon_
A3122_9B47_ZIP=$case_zip cargo test --locked --offline -p protocol --lib \
    uarp::case_transfer::tests::stock_9b47_serves_all_original_rose_but_requires_ticket_to_stage \
    -- --ignored --exact
A3122_9B47_ZIP=$case_zip cargo test --locked --offline -p protocol --test a3122_case \
    replay_real_case_archive -- --ignored --nocapture
cargo run --quiet --locked --offline -p linux -- firmware replay-rose \
    < "$here/case-discovery.trace" > "$scratch/observed.jsonl"
python3 -B - "$scratch/observed.jsonl" <<'PY'
import json
import sys
from pathlib import Path
reset, discovery, offer = map(json.loads, Path(sys.argv[1]).read_text().splitlines())
if not (reset == {"event": "reset"} and discovery["endpoint"] == 1
        and discovery["status"] == 0 and discovery["version"] == 5
        and offer["event"] == "offer" and offer["direction"] == "rx" and offer["endpoint"] == 1
        and offer["dynamic"] and offer["tag"] == "MTIC" and offer["asset_bytes"] == 8463):
    raise SystemExit("unexpected events in the historical A3122 replay")
print("Historical discovery and MTIC descriptor replay passed.")
PY
# Reproduce the early diagnostic that withdrew at the first ROSE pull.
# Later live transfers answered this request and served the complete payload.
python3 -B - "$scratch/pull.trace" <<'PY'
import struct
import sys
from pathlib import Path
def relay(kind, body):
    inner = struct.pack(">3H", kind, len(body), 1) + body
    return (struct.pack(">4H", 0x1b, len(inner) + 2, 1, 1) + inner).hex()
desc = struct.pack(">4sHH5IH", bytes(4), 1, 7, 9, 1, 47, 0, 17881231, 19)
pull = struct.pack(">HIH", 7, 15758161, 206)
Path(sys.argv[1]).write_text("\n".join(("reset", "tx " + relay(5, desc), "rx " + relay(13, desc),
                                       "rx " + relay(6, pull), "tx " + relay(12, b"\0\7"))) + "\n")
PY
cargo run --quiet --locked --offline -p linux -- firmware replay-rose \
    < "$scratch/pull.trace" > "$scratch/pull.jsonl"
python3 -B "$here/progress.py" A3122 "$case_zip" 1 < "$scratch/pull.jsonl" > "$scratch/sections.jsonl"
python3 -B - "$scratch/sections.jsonl" <<'PY'
import json
import sys
from pathlib import Path
offer, pull, withdrawal = map(json.loads, Path(sys.argv[1]).read_text().splitlines())
if not (offer["event"] == "stock-descriptor" and pull == {
    "event": "range-request", "tag": "ROSE", "area": "data", "relative_offset": 0,
    "bytes": 206, "superbinary_offset": 15758161} and withdrawal["event"] == "host-withdrew"):
    raise SystemExit("range localization failed")
print("Synthetic 206-byte ROSE pull matched the stock archive; host withdrew before serving data.")
PY
cargo build --locked --offline -p linux --bin calvados --message-format=json > "$scratch/artifacts.jsonl"
binary=$(python3 -B - "$scratch/artifacts.jsonl" <<'PY'
import json
import sys
from pathlib import Path
paths = [m["executable"] for m in map(json.loads, Path(sys.argv[1]).read_text().splitlines())
         if m.get("reason") == "compiler-artifact" and m["target"]["name"] == "calvados" and m.get("executable")]
path, = paths
print(path)
PY
)
python3 -B "$here/check_capture.py" "$binary" "$case_zip" "$buds_zip"
python3 -B "$here/check_rap_exchange.py" "$scratch/builder" "$binary" "$case_zip" "$buds_zip"
python3 -B "$here/check_daemon_session.py" "$case_zip" "$scratch/builder" "$binary"
