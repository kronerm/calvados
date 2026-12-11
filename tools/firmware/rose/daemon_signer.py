"""Private Rap worker for one Linux daemon-owned UARP session."""

import asyncio
import json
import os
from pathlib import Path
import socket
import struct
import subprocess
import sys


# A relayed AACP frame fits within 4096 bytes. Bound the JSON metadata and
# hexadecimal representation together; SOCK_SEQPACKET preserves each record.
MAX_DATAGRAM = 16 * 1024
MAX_RESPONSE = 1 << 20


async def _send_response(channel, response, session):
    """Send a bounded TSS reply as length-prefixed SOCK_SEQPACKET records.

    R + total u32 + first bytes starts the reply; C + bytes continues it.
    The owner must discard an incomplete reply on reset or channel closure.
    """
    if not isinstance(response, bytes) or not 0 < len(response) <= MAX_RESPONSE:
        raise ValueError("invalid TSS reply size or type")
    loop = asyncio.get_running_loop()
    first = response[:MAX_DATAGRAM - 5]
    if session.closed:
        return
    await loop.sock_sendall(channel, b"R" + struct.pack(">I", len(response)) + first)
    for offset in range(len(first), len(response), MAX_DATAGRAM - 1):
        if session.closed:
            return
        await loop.sock_sendall(channel, b"C" + response[offset:offset + MAX_DATAGRAM - 1])


async def serve(channel, session):
    """Follow this one connection and report only the signing outcome to its owner."""
    loop = asyncio.get_running_loop()
    channel.setblocking(False)
    body_ready = asyncio.Event()

    async def receive():
        while not session.closed:
            packet = await loop.sock_recv(channel, MAX_DATAGRAM + 1)
            if not packet:
                return
            if len(packet) > MAX_DATAGRAM:
                raise ValueError("oversized session event")
            record = json.loads(packet)
            session.observe(record["event"], bytes.fromhex(record["wire"]))
            if session.body is not None:
                body_ready.set()

    async def obtain():
        await body_ready.wait()
        # The owner validates the complete response again before inserting its
        # ticket into the challenge body retained on the same connection.
        return await session.obtain_response()

    reader = asyncio.create_task(receive())
    signer = asyncio.create_task(obtain())
    try:
        done, _ = await asyncio.wait((reader, signer), return_when=asyncio.FIRST_COMPLETED)
        if reader in done:
            reader.result()
            return  # A close, reset or rescind wins over simultaneous completion.
        response = signer.result()
        if not session.closed and response is not None:
            await _send_response(channel, response, session)
    except (ValueError, KeyError, TypeError, RecursionError, struct.error, OSError, subprocess.SubprocessError) as error:
        stage = getattr(error, "stage", b"")
        if stage not in (b"C", b"P", b"B", b"T", b"V"):
            stage = b""
        if not session.closed or stage:
            try:
                channel.send(b"F" + stage)
            except OSError:
                pass  # The daemon may already have retired the channel.
    finally:
        session.close()
        for task in (reader, signer):
            task.cancel()
        await asyncio.gather(reader, signer, return_exceptions=True)


def _controller(channel, worker):
    """Accept only an anonymous socketpair created by this installation's daemon."""
    peer_pid, peer_uid, _ = struct.unpack("iII", channel.getsockopt(socket.SOL_SOCKET,
                                                                  socket.SO_PEERCRED, 12))
    if (channel.family != socket.AF_UNIX or channel.getsockopt(socket.SOL_SOCKET, socket.SO_TYPE)
            != socket.SOCK_SEQPACKET or channel.getsockname() or channel.getpeername()
            or peer_pid != os.getppid() or peer_uid != os.geteuid()):
        raise ValueError("invalid private channel")
    # /PREFIX/lib/calvados/rap/daemon_signer.py belongs to /PREFIX/bin/calvados.
    parser = worker.parents[3] / "bin" / "calvados"
    if not os.path.samefile(f"/proc/{peer_pid}/exe", parser):
        raise ValueError("unexpected parent executable")
    return parser


def _check_runtime(worker):
    # Load the same trust store and resolve the native helper's shared symbols
    # before the controller opens a Bluetooth session.
    import ssl

    from apple_tss import _APPLE_ROOT

    try:
        ssl.SSLContext(ssl.PROTOCOL_TLS_CLIENT).load_verify_locations(cafile=_APPLE_ROOT)
    except (OSError, ssl.SSLError):
        return 3
    try:
        curl = subprocess.run(["/usr/bin/curl", "--disable", "--version"], env={},
                              capture_output=True, timeout=5, check=True)
        if not any(b"https" in line.split()[1:] for line in curl.stdout.splitlines()
                   if line.startswith(b"Protocols:")):
            return 4
    except (OSError, subprocess.SubprocessError):
        return 4
    try:
        subprocess.run([worker.with_name("rose-builder"), "--check-runtime"],
                       env={"LD_BIND_NOW": "1"}, stdin=subprocess.DEVNULL,
                       stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL, timeout=5, check=True)
    except (OSError, subprocess.SubprocessError):
        return 5
    return 0


def main():
    preflight = sys.argv[1:] == ["--check-runtime"]
    if not preflight and len(sys.argv) != 4:
        return 2
    worker = Path(__file__).resolve()
    # -I drops script-relative imports. Only this installation's helpers belong here.
    sys.path.insert(0, str(worker.parent))
    from session_signer import CaseSigningSession

    try:
        # Keep fd 0 away from the native builder, curl and parser subprocesses.
        # The duplicate of the owner's endpoint is non-inheritable.
        with socket.socket(fileno=os.dup(0)) as channel:
            parser = _controller(channel, worker)
            with open(os.devnull, "rb") as null:
                os.dup2(null.fileno(), 0)
            if preflight:
                return _check_runtime(worker)
            archive, parent, builder = sys.argv[1:]
            if not os.path.samefile(builder, worker.with_name("rose-builder")):
                return 2
            session = CaseSigningSession(Path(archive), int(parent), Path(builder), parser)
            asyncio.run(serve(channel, session))
    except Exception:
        # An accessory response or a local parser exception can contain
        # device-unique fields. Exit status is sufficient for the daemon.
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main())
