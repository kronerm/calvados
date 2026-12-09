"""Replay the signer leg with a synthetic case identity and an in-memory TSS peer."""
import json
import plistlib
import stat
import subprocess
import sys
import tempfile
from pathlib import Path

from package import inspect


def simulated_tss(request, identity, components):
    # This peer models the documented response envelope. Its output is an
    # opaque test marker and cannot authorize a firmware installation.
    accepted = (request.get("@Rap,Ticket") is True
                and all(request.get(k) == v for k, v in (identity | components).items()))
    if not accepted:
        return b"STATUS=94&MESSAGE=not eligible"
    return (b"STATUS=0&MESSAGE=SUCCESS&REQUEST_STRING="
            + plistlib.dumps({"Rap,Ticket": b"offline-response-marker"}))


def check(builder, client, case_zip, buds_zip):
    _, _, components = inspect("A3122", case_zip)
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


if __name__ == "__main__":
    check(*(Path(arg).resolve() for arg in sys.argv[1:]))
