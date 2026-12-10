"""Private Rap worker lifecycle checks. All channels are anonymous socketpairs."""
import asyncio
import json
import socket
import subprocess
import sys
import tempfile
import unittest
from contextlib import ExitStack
from pathlib import Path

from daemon_signer import MAX_DATAGRAM, serve


class SigningFixture:
    def __init__(self):
        self.body = None
        self.closed = False
        self.started = asyncio.Event()
        self.release = asyncio.Event()

    def observe(self, event, wire):
        if event["event"] == "reset":
            self.close()
        else:
            self.body = wire

    async def obtain_response(self):
        self.started.set()
        await self.release.wait()
        return b"fixture ticket contents"

    def close(self):
        self.closed = True
        self.body = None


class PrivateWorker(unittest.IsolatedAsyncioTestCase):
    async def asyncSetUp(self):
        self.sockets = ExitStack()
        self.addCleanup(self.sockets.close)
        self.owner, worker = [self.sockets.enter_context(s) for s in
                              socket.socketpair(socket.AF_UNIX, socket.SOCK_SEQPACKET)]
        self.owner.setblocking(False)
        self.session = SigningFixture()
        self.worker = asyncio.create_task(serve(worker, self.session))

    async def asyncTearDown(self):
        self.owner.close()
        await asyncio.wait_for(self.worker, 2)
        self.assertTrue(self.session.closed)

    def send(self, kind, wire=b""):
        self.owner.send(json.dumps({"event": {"event": kind}, "wire": wire.hex()}).encode())

    async def test_reply_contains_only_status(self):
        self.send("body", b"fixture")
        await asyncio.wait_for(self.session.started.wait(), 2)
        self.session.release.set()
        outcome = await asyncio.wait_for(asyncio.get_running_loop().sock_recv(self.owner, 128), 2)
        self.assertEqual(outcome, b"ticket")

    async def test_reset_discards_inflight_result(self):
        self.send("body", b"fixture")
        await asyncio.wait_for(self.session.started.wait(), 2)
        self.send("reset")
        await asyncio.wait_for(self.worker, 2)
        with self.assertRaises(BlockingIOError):
            self.owner.recv(128)

    async def test_abandoned_connection_cancels_pending_request(self):
        self.send("body", b"fixture")
        await asyncio.wait_for(self.session.started.wait(), 2)
        self.owner.close()
        await asyncio.wait_for(self.worker, 2)

    async def test_oversized_datagram(self):
        self.owner.send(b" " * (MAX_DATAGRAM + 1))
        reply = await asyncio.wait_for(asyncio.get_running_loop().sock_recv(self.owner, 128), 2)
        self.assertEqual(reply, b"refused")
        self.assertFalse(self.session.started.is_set())


class PrivateEndpoint(unittest.TestCase):
    def test_pipe_is_not_a_signer_entry_point(self):
        result = subprocess.run([sys.executable, "-I", "-B", Path(__file__).with_name("daemon_signer.py"),
                                 "/missing", "1", "/missing"], input=b"private-marker",
                                capture_output=True, timeout=5)
        self.assertNotEqual(result.returncode, 0)
        self.assertEqual(result.stdout + result.stderr, b"")

    def test_foreign_parent_socket_is_not_accepted(self):
        # The socket is genuinely inherited from this test process. Only the
        # executable-identity check should reject it, before archive handling.
        script = """import socket, sys
from pathlib import Path
sys.path.insert(0, sys.argv[1])
from daemon_signer import _controller
with socket.socket(fileno=0) as channel:
    try:
        _controller(channel, Path(sys.argv[2]))
    except ValueError as exc:
        sys.exit(0 if str(exc) == "unexpected parent executable" else 1)
    sys.exit(1)
"""
        channel, peer = socket.socketpair(socket.AF_UNIX, socket.SOCK_SEQPACKET)
        with channel, peer, tempfile.TemporaryDirectory() as tmp:
            prefix = Path(tmp)
            (prefix / "bin").mkdir()
            (prefix / "bin/calvados").symlink_to("/usr/bin/true")
            worker = prefix / "lib/calvados/rap/daemon_signer.py"
            result = subprocess.run([sys.executable, "-I", "-B", "-c", script,
                                     Path(__file__).parent, worker], stdin=channel,
                                    capture_output=True, timeout=5)
        self.assertEqual(result.returncode, 0)
        self.assertEqual(result.stdout + result.stderr, b"")
