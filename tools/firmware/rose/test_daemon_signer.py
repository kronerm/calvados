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
from unittest import mock

from daemon_signer import MAX_DATAGRAM, serve
from session_signer import CaseSigningSession, SigningFailure


class SigningFixture:
    def __init__(self):
        self.body = None
        self.closed = False
        self.started = asyncio.Event()
        self.release = asyncio.Event()
        self.response = b"fixture ticket contents"
        self.failure_stage = None
        self.fail_capture = False

    def observe(self, event, wire):
        if self.fail_capture:
            self.close()
            raise SigningFailure(b"C")
        if event["event"] == "reset":
            self.close()
        else:
            self.body = wire

    async def obtain_response(self):
        self.started.set()
        await self.release.wait()
        if self.failure_stage:
            self.closed = self.failure_stage == b"C"
            raise SigningFailure(self.failure_stage)
        return self.response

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

    async def response(self):
        first = await asyncio.wait_for(
            asyncio.get_running_loop().sock_recv(self.owner, MAX_DATAGRAM), 2)
        self.assertTrue(first.startswith(b"R"))
        total = int.from_bytes(first[1:5], "big")
        self.assertTrue(0 < total <= 1 << 20)
        chunks = [first[5:]]
        while sum(map(len, chunks)) < total:
            part = await asyncio.wait_for(
                asyncio.get_running_loop().sock_recv(self.owner, MAX_DATAGRAM), 2)
            self.assertTrue(part.startswith(b"C"))
            chunks.append(part[1:])
        data = b"".join(chunks)
        self.assertEqual(len(data), total)
        return data

    async def test_reply_is_length_bounded_and_contains_tss_response(self):
        self.send("body", b"fixture")
        await asyncio.wait_for(self.session.started.wait(), 2)
        self.session.release.set()
        self.assertEqual(await self.response(), self.session.response)

    async def test_large_reply_uses_bounded_continuation_records(self):
        self.session.response = bytes(range(256)) * 256
        self.send("body", b"fixture")
        await asyncio.wait_for(self.session.started.wait(), 2)
        self.session.release.set()
        self.assertEqual(await self.response(), self.session.response)

    async def test_oversized_tss_reply_is_refused(self):
        self.session.response = b"x" * ((1 << 20) + 1)
        self.send("body", b"fixture")
        await asyncio.wait_for(self.session.started.wait(), 2)
        self.session.release.set()
        outcome = await asyncio.wait_for(asyncio.get_running_loop().sock_recv(self.owner, 128), 2)
        self.assertEqual(outcome, b"F")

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
        self.assertEqual(reply, b"F")
        self.assertFalse(self.session.started.is_set())

    async def test_capture_failure_reports_stage_even_after_session_closes(self):
        self.session.fail_capture = True
        self.send("body", b"fixture")
        reply = await asyncio.wait_for(asyncio.get_running_loop().sock_recv(self.owner, 128), 2)
        self.assertEqual(reply, b"FC")


class PrivateEndpoint(unittest.TestCase):
    def test_pipe_is_not_a_signer_entry_point(self):
        result = subprocess.run([sys.executable, "-I", "-B", Path(__file__).with_name("daemon_signer.py"),
                                 "/missing", "1", "/missing"], input=b"private-marker",
                                capture_output=True, timeout=5)
        self.assertNotEqual(result.returncode, 0)
        self.assertEqual(result.stdout + result.stderr, b"")


class SigningStages(unittest.IsolatedAsyncioTestCase):
    def test_capture_parser_error_is_reduced_to_a_fixed_stage(self):
        class BadCapture:
            asset = 7

            def observe(self, _event, _wire):
                raise ValueError("private diagnostic marker")

        session = object.__new__(CaseSigningSession)
        session.closed = session.submitted = False
        session.offered = session.accepted = True
        session.parent = 5
        session.capture = BadCapture()
        session.body = None
        event = {"event": "range-response", "endpoint": 1,
                 "direction": "rx", "asset": 7}
        with self.assertRaises(SigningFailure) as raised:
            session.observe(event, b"synthetic")
        self.assertEqual(raised.exception.stage, b"C")
        self.assertEqual(str(raised.exception), "signing step failed")
        self.assertTrue(session.closed)

    async def test_only_fixed_stage_codes_cross_the_private_channel(self):
        for stage in (b"C", b"P", b"B", b"T", b"V"):
            with self.subTest(stage=stage):
                owner, worker = socket.socketpair(socket.AF_UNIX, socket.SOCK_SEQPACKET)
                with owner, worker:
                    owner.setblocking(False)
                    session = SigningFixture()
                    session.failure_stage = stage
                    task = asyncio.create_task(serve(worker, session))
                    owner.send(json.dumps({"event": {"event": "body"}, "wire": "00"}).encode())
                    await asyncio.wait_for(session.started.wait(), 2)
                    session.release.set()
                    reply = await asyncio.wait_for(
                        asyncio.get_running_loop().sock_recv(owner, 128), 2)
                    self.assertEqual(reply, b"F" + stage)
                    await asyncio.wait_for(task, 2)

    async def test_signing_steps_produce_their_own_fixed_stage(self):
        for stage, failing in ((b"P", "im4m_device_parameters"),
                               (b"B", "rap_request_bytes"),
                               (b"T", "_post_if_active"),
                               (b"V", "_check_response")):
            with self.subTest(stage=stage):
                session = object.__new__(CaseSigningSession)
                session.closed = session.submitted = False
                session.body = b"synthetic challenge"
                session.components = {}
                session.parent = 7
                session.builder = Path("/unused")
                session.client = Path("/unused")
                with (mock.patch("session_signer.im4m_device_parameters", return_value={}) as parse,
                      mock.patch("session_signer.rap_request_bytes", return_value=b"request") as build,
                      mock.patch.object(CaseSigningSession, "_post_if_active", return_value=b"response") as post,
                      mock.patch("session_signer._check_response") as validate):
                    target = {"im4m_device_parameters": parse, "rap_request_bytes": build,
                              "_post_if_active": post, "_check_response": validate}[failing]
                    target.side_effect = ValueError("private diagnostic marker")
                    with self.assertRaises(SigningFailure) as raised:
                        await session.obtain_response()
                    self.assertEqual(raised.exception.stage, stage)

class PrivateParentCheck(unittest.TestCase):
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
