"""Replay the signer leg with a synthetic case identity and an in-memory TSS peer."""
import base64
import hashlib
import json
import plistlib
import re
import stat
import struct
import subprocess
import sys
import tempfile
import zipfile
from pathlib import Path

from check_capture import fixture, request_asset, tlv
from package import PREFIX, inspect


def simulated_tss(request, identity, components):
    # This peer models the documented response envelope. Its output is an
    # opaque test marker and cannot authorize a firmware installation.
    fields = {k: v for k, v in request.items() if k.startswith("Rap,")}
    # plist serialization also distinguishes integers from booleans.
    accepted = (request.get("@Rap,Ticket") is True
                and plistlib.dumps(fields) == plistlib.dumps(identity | components))
    if not accepted:
        return b"STATUS=94&MESSAGE=not eligible"
    return (b"STATUS=0&MESSAGE=SUCCESS&REQUEST_STRING="
            + plistlib.dumps({"Rap,Ticket": b"offline-response-marker"}))


def check(builder, client, case_zip, buds_zip):
    stock, _, components = inspect("A3122", case_zip)
    identity = {"Rap,ECID": 0x1234, "Rap,Nonce": b"offline-challenge", "Rap,SecurityMode": False}
    with tempfile.TemporaryDirectory() as tmp:
        tmp = Path(tmp)
        params, request, response = (tmp / name for name in ("params", "request", "response"))
        params.write_bytes(plistlib.dumps(identity))
        command = [sys.executable, "-B", Path(__file__).with_name("package.py"),
                   "prepare-rap", case_zip, params, request, "--builder", builder]
        inspect_response = [client, "firmware", "inspect-rap-response", response]
        def run(args):
            return subprocess.run(args, capture_output=True, timeout=15)

        built = run(command)
        built.check_returncode()
        assert json.loads(built.stdout)["submitted"] is False
        assert stat.S_IMODE(request.stat().st_mode) == 0o600
        assert b"offline-challenge" not in built.stdout + built.stderr
        original = request.read_bytes()
        assert run(command).returncode and request.read_bytes() == original
        decoded = plistlib.loads(original)
        response.write_bytes(simulated_tss(decoded, identity, components))
        checked = run(inspect_response)
        checked.check_returncode()
        assert b"23 bytes" in checked.stdout and b"offline-response-marker" not in checked.stdout
        response.write_bytes(simulated_tss(decoded, identity | {"Rap,ECID": 1}, components))
        assert run(inspect_response).returncode
        print("A3122 9B47: native request, synthetic TSS success and refusal verified offline")

        request.unlink()
        for archive, device in (
                (buds_zip, params.read_bytes()),
                (case_zip, plistlib.dumps({"Rap,ECID": 1, "Rap,NonceHash": b"hash"})),
                (case_zip, params.read_bytes().replace(b"4660", b"18446744073709551616")),
                (case_zip, params.read_bytes().replace(b"</dict>", b"<key>Rap,ECID</key><integer>1</integer></dict>"))):
            params.write_bytes(device)
            invalid = run(command[:4] + [archive] + command[5:])
            assert invalid.returncode and not request.exists()
            assert b"offline-challenge" not in invalid.stdout + invalid.stderr
        print("Wrong archive, hash-only challenge, out-of-range and duplicate identity rejected")

        check_im4m_paths(tmp, builder, client, case_zip, components, stock)


def check_im4m_paths(tmp, builder, client, archive, components, stock):
    challenge = b"synthetic-case-challenge"
    nonce_hash = hashlib.sha256(challenge).digest()
    ecid = 0x0102030405060708
    identity = {
        "Rap,BoardID": 3, "Rap,ChipID": 17, "Rap,ECID": ecid, "Rap,Nonce": challenge,
        "Rap,SecurityDomain": 1, "Rap,SecurityMode": True, "Rap,ProductionMode": False,
    }
    encoded = b"".join(tlv(tag, data) for tag, data in [
        (0x88B29104, struct.pack(">I", 3)), (0x88B29105, struct.pack(">I", 17)),
        (0x88B29106, struct.pack(">Q", ecid)), (0x88B29107, challenge), (0x88B29108, nonce_hash),
        (0x88B29109, struct.pack(">I", 1)), (0x88B2910A, struct.pack(">I", 1)),
        (0x88B2910B, struct.pack(">I", 0)),
    ])
    asset = request_asset(components, identity=encoded)
    body = tmp / "case-request.uarp"
    body.write_bytes(asset)

    # The incoming IM4M asset and timing are synthetic. Read the actual range
    # from the pinned unmodified A3122 ZIP, independently of the trace decoder.
    offset = stock["ROSE"]["data_offset"]
    with zipfile.ZipFile(archive) as source, source.open(PREFIX + "firmware.uarp") as image:
        image.seek(offset)
        prefix = image.read(206)
    assert hashlib.sha256(prefix).hexdigest() == "3da823b1d8e769721cb50136f0ae4710c120c5b8720ed0c03b76f9606d9c3039"
    desc = struct.pack(">4sHH5IH", bytes(4), 1, 1, *stock["version"],
                       stock["superbinary_bytes"], stock["payload_count"])
    firmware = [("tx", 5, desc), ("rx", 13, desc)]
    pull = struct.pack(">HIH", 1, offset, len(prefix))
    rose = [("rx", 6, pull), ("tx", 7, b"\0\0" + pull + struct.pack(">H", len(prefix)) + prefix)]
    here = Path(__file__).parent
    request, response = tmp / "tss-request.plist", tmp / "tss-response"
    prepare = [sys.executable, "-B", here / "package.py", "prepare-rap", archive, body, request,
               "--builder", builder, "--im4m-parent"]
    trace = tmp / "synthetic-case.trace"
    capture = [sys.executable, "-B", here / "capture_request.py", client, "A3122", archive, "1", "9",
               trace, "--prepare-rap", request, "--builder", builder, "--parent-asset"]
    replay = [client, "firmware", "replay-rap-reply", body, response]
    secret_markers = (challenge, base64.b64encode(challenge), base64.b64encode(nonce_hash),
                      str(ecid).encode(), b"offline-response-marker")

    def run(args, *, success=True):
        result = subprocess.run(args, capture_output=True, timeout=15)
        assert not any(marker in result.stdout + result.stderr for marker in secret_markers)
        assert (result.returncode == 0) == success, f"unexpected status from {Path(args[0]).name}"
        return result.stdout

    def prepared(command):
        report = json.loads(run(command + ["1"]))
        assert report["submitted"] is False
        assert stat.S_IMODE(request.stat().st_mode) == 0o600
        built = plistlib.loads(request.read_bytes())
        request.unlink()
        fields = {key: value for key, value in built.items() if key.startswith("Rap,")}
        assert built.get("@Rap,Ticket") is True
        assert plistlib.dumps(fields) == plistlib.dumps(identity | components)
        return built

    reference = prepared(prepare)
    run(prepare + ["2"], success=False)
    assert not request.exists()
    for offer_first in (True, False):
        before, after = (firmware, rose) if offer_first else (firmware + rose, [])
        lines = fixture(asset, 1, tag=b"IM4M", before_offer=before, after_echo=after)
        trace.write_text("\n".join(lines) + "\n")
        built = prepared(capture)
        # Native request headers contain volatile IDs; the Rap keys above
        # are what must agree between the raw body and both trace schedules.
        response.write_bytes(simulated_tss(built, identity, components))
        assert response.read_bytes() == simulated_tss(reference, identity, components)
        report = re.fullmatch(rb"IM4M reply replayed: (\d+) ticket bytes, (\d+) SuperBinary bytes "
                              rb"\(signature and device binding unverified\)\s*", run(replay + ["1"]))
        assert report and int(report[1]) == len(b"offline-response-marker") and int(report[2]) > int(report[1])
        run(replay + ["2"], success=False)
        run(capture + ["2"], success=False)
        assert not request.exists()
        response.write_bytes(simulated_tss(built, identity | {"Rap,ECID": ecid + 1}, components))
        run(replay + ["1"], success=False)
        order = "before" if offer_first else "after"
        print(f"A3122 offline: IM4M {order} 206 stock ROSE bytes; native request matched, reply replayed, "
              "wrong parent and TSS refusal rejected")


if __name__ == "__main__":
    check(*(Path(arg).resolve() for arg in sys.argv[1:]))
