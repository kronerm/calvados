"""Run the Linux daemon's opt-in session hook with synthetic case traffic."""
import hashlib
import json
import os
import plistlib
import struct
import subprocess
import sys
import tempfile
import time
import zipfile
from pathlib import Path

from check_capture import fixture, request_asset, tlv
from check_rap_exchange import simulated_tss
from package import inspect
from test_apple_tss import Fixture, local_tss


def case_trace(stock, prefix, asset, *, model=b"A3122", echo=True, offer_first=True, serve=True):
    # The model belongs to the downstream case, independently of the earbuds.
    identified = [("tx", 3, struct.pack(">I", 2)),
                  ("rx", 4, struct.pack(">HII", 0, 2, len(model)) + model)]
    parent = struct.pack(">4sHH5IH", bytes(4), 1, 1, *stock["version"],
                         stock["superbinary_bytes"], stock["payload_count"])
    firmware = [("tx", 5, parent)]
    if echo:
        firmware.append(("rx", 13, parent))
    pull = struct.pack(">HIH", 1, stock["ROSE"]["data_offset"], len(prefix))
    rose = [("rx", 6, pull)]
    if serve:
        rose.append(("tx", 7, b"\0\0" + pull + struct.pack(">H", len(prefix)) + prefix))
    before = identified + firmware + ([] if offer_first else rose)
    after = rose if offer_first else []
    # The fixture reset precedes the synthetic link attachment.
    return fixture(asset, 1, tag=b"IM4M", before_offer=before, after_echo=after)[1:]


def worker_script(root, client, port, cert):
    # The ignored Rust test starts this worker through the same private
    # channel as the daemon. A test worker can contact only the loopback peer.
    return f"""import asyncio
import os
import socket
import sys
from pathlib import Path
sys.path.insert(0, {str(root)!r})
import apple_tss
apple_tss._ENDPOINT = 'https://127.0.0.1:{port}/TSS/controller?action=2'
apple_tss._APPLE_ROOT = Path({str(cert)!r})
from daemon_signer import _controller, serve
from session_signer import CaseSigningSession
archive, parent, builder = sys.argv[1:]
session = CaseSigningSession(Path(archive), int(parent), Path(builder), Path({str(client)!r}))
with socket.socket(fileno=os.dup(0)) as channel:
    _controller(channel, Path(__file__).resolve())
    with open(os.devnull, "rb") as null:
        os.dup2(null.fileno(), 0)
    asyncio.run(serve(channel, session))
"""


class DelayedReply(Fixture):
    def send_response(self, code, message=None):
        # do_POST has already received the body. Wait for the synthetic
        # Bluetooth link to be closed before returning the fixture's reply.
        directory = self.server.control
        (directory / "post-received").touch()
        deadline = time.monotonic() + 10
        while not (directory / "link-closed").exists():
            if time.monotonic() >= deadline:
                raise TimeoutError("test client did not close the simulated link")
            time.sleep(0.01)
        try:
            super().send_response(code, message)
        except (BrokenPipeError, ConnectionResetError):
            pass


class WaitForKeepalive(Fixture):
    def send_response(self, code, message=None):
        # A local signing reply remains pending until the production bridge
        # emits a read-only UARP keepalive on its virtual case connection.
        marker = self.server.control / "keepalive-seen"
        deadline = time.monotonic() + 10
        while not marker.exists():
            if time.monotonic() >= deadline:
                raise TimeoutError("daemon did not send a signing keepalive")
            time.sleep(0.01)
        super().send_response(code, message)


def check(archive, builder, client):
    stock, _, components = inspect("A3122", archive)
    with zipfile.ZipFile(archive) as source, source.open(stock["image_entry"]) as image:
        image.seek(stock["ROSE"]["data_offset"])
        prefix = image.read(206)
    assert hashlib.sha256(prefix).hexdigest() == "3da823b1d8e769721cb50136f0ae4710c120c5b8720ed0c03b76f9606d9c3039"
    identity = {"Rap,ECID": 88, "Rap,Nonce": hashlib.sha256(b"synthetic-daemon-fixture").digest(),
                "Rap,SecurityMode": True, "Rap,ProductionMode": False,
                "Rap,SocLiveNonce": False}
    requested_components = {key: value | {"ESEC": True, "EPRO": False, "Trusted": True}
                            for key, value in components.items()}
    asset = request_asset(components, identity=tlv(0x88B29106, struct.pack(">Q", identity["Rap,ECID"]))
                          + tlv(0x88B29107, b"raw-case")
                          + tlv(0x88B29108, identity["Rap,Nonce"])
                          + tlv(0x88B2910A, b"\x00\x00\x00\x01")
                          + tlv(0x88B2910B, bytes(4))
                          + tlv(0x88B29118, b"\x00"))
    parent_field = tlv(0x88B29102, b"\x00\x01")
    assert asset.count(parent_field) == 1
    active_asset = asset.replace(parent_field, tlv(0x88B29102, b"\x00\x07"), 1)
    expected = simulated_tss(identity | requested_components | {"@Rap,Ticket": True},
                             identity, requested_components)
    scenarios = [
        ("IM4M before ROSE", {}, "im4m-first", "ticket"),
        ("IM4M after ROSE", {"offer_first": False}, "rose-first", "ticket"),
        ("ROSE requested but not served", {"serve": False}, "unknown", "ticket"),
        ("different case model", {"model": b"A9999"}, "unknown", "no-request"),
        ("firmware offer not echoed", {"echo": False}, "unknown", "no-request"),
        ("Apple refusal", {}, "im4m-first", "refused"),
        ("link lost while signing", {}, "im4m-first", "revoked"),
    ]
    root = Path(__file__).resolve().parent
    with local_tss() as (server, cert), tempfile.TemporaryDirectory() as tmp:
        directory = Path(tmp)
        built = subprocess.run(["cargo", "test", "--offline", "--locked", "--no-run",
                                "--message-format=json", "-p", "linux", "--bin", "calvados"],
                               check=True, stdout=subprocess.PIPE, timeout=120)
        [harness] = [row["executable"] for row in map(json.loads, built.stdout.splitlines())
                     if row.get("executable") and row["target"]["name"] == "calvados"
                     and row["profile"]["test"]]
        # The production worker checks both SO_PEERCRED and the actual parent
        # executable against its installation prefix.
        (directory / "bin").mkdir()
        (directory / "bin/calvados").symlink_to(harness)
        worker = directory / "lib/calvados/rap/loopback_worker.py"
        worker.parent.mkdir(parents=True)
        worker.write_text(worker_script(root, client, server.server_port, cert))
        (directory / "challenge.uarp").write_bytes(active_asset)
        (directory / "tss-response.bin").write_bytes(expected)
        (directory / "stock-offsets.json").write_text(json.dumps({
            section["tag"]: section["data"][0] for section in stock["ranges"]
            if section["tag"] in ("BAPP", "NERF", "ROSE")
        } | {"ROSE_END": stock["ROSE"]["data_offset"] + stock["ROSE"]["bytes"]}))
        env = os.environ | {"CALVADOS_RAP_TEST_DIR": str(directory), "A3122_9B47_ZIP": str(archive),
                            "CALVADOS_RAP_TEST_BUILDER": str(builder)}
        for name, options, order, outcome in scenarios:
            trace = case_trace(stock, prefix, asset, **options)
            (directory / "case.trace").write_text("\n".join(trace) + "\n")
            (directory / "order").write_text(order)
            (directory / "expected").write_text(outcome)
            server.requests.clear()
            server.control = directory
            server.RequestHandlerClass = DelayedReply if outcome == "revoked" else Fixture
            server.reply = b"STATUS=94&MESSAGE=REFUSED" if outcome == "refused" else expected
            result = subprocess.run(
                [harness, "--ignored", "--exact", "rap_session::integration::daemon_session_over_loopback"],
                env=env, capture_output=True, timeout=60)
            if result.returncode or b"1 passed" not in result.stdout:
                # The Rust harness reports only the assertion and public status.
                raise AssertionError(f"daemon scenario {name}: {result.stdout.decode()} {result.stderr.decode()}")
            if outcome == "no-request":
                assert not server.requests, name
            else:
                [(path, body)] = server.requests
                assert path == "/TSS/controller?action=2"
                assert simulated_tss(plistlib.loads(body), identity, requested_components) == expected
            print(f"Daemon/loopback TLS: {name} verified")

        # Unlike the passive recorder above, this harness drives the real
        # opt-in case sender. A virtual case echoes and pulls the offer, serves
        # a synthetic challenge, then pulls the host's signed IM4M response.
        for order, active_outcome in (("im4m-first", "ticket"),
                                      ("rose-first", "ticket"),
                                      ("rose-first", "ticket-rejected"),
                                      ("im4m-first", "refused")):
            (directory / "order").write_text(order)
            (directory / "active-outcome").write_text(active_outcome)
            keepalive = directory / "keepalive-seen"
            keepalive.unlink(missing_ok=True)
            server.requests.clear()
            server.RequestHandlerClass = WaitForKeepalive
            server.reply = (expected if active_outcome != "refused"
                            else b"STATUS=94&MESSAGE=REFUSED")
            result = subprocess.run(
                [harness, "--ignored", "--exact",
                 "rap_session::integration::daemon_case_update_over_loopback"],
                env=env, capture_output=True, timeout=60)
            if result.returncode or b"1 passed" not in result.stdout:
                raise AssertionError(f"active daemon scenario {order}/{active_outcome}: "
                                     f"{result.stdout.decode()} {result.stderr.decode()}")
            [(path, body)] = server.requests
            assert path == "/TSS/controller?action=2"
            assert simulated_tss(plistlib.loads(body), identity, requested_components) == expected
            assert keepalive.exists()
            print(f"Daemon/loopback TLS: active case {order}/{active_outcome} verified")

        server.requests.clear()
        server.RequestHandlerClass = Fixture
        result = subprocess.run(
            [harness, "--ignored", "--exact",
             "rap_session::integration::daemon_case_abort_over_loopback"],
            env=env, capture_output=True, timeout=20)
        if result.returncode or b"1 passed" not in result.stdout:
            raise AssertionError(f"active daemon abort: {result.stdout.decode()} {result.stderr.decode()}")
        assert not server.requests
        print("Daemon/virtual case: parent rescinded before hold cancellation")


if __name__ == "__main__":
    check(*(Path(arg).resolve() for arg in sys.argv[1:]))
