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
        # The daemon does not install a ticket. Keep even a successful
        # response inside this worker and expose only a fixed-size outcome.
        return (await session.obtain_response()) is not None

    reader = asyncio.create_task(receive())
    signer = asyncio.create_task(obtain())
    try:
        done, _ = await asyncio.wait((reader, signer), return_when=asyncio.FIRST_COMPLETED)
        if reader in done:
            reader.result()
            return  # A close, reset or rescind wins over simultaneous completion.
        if not session.closed and signer.result():
            channel.send(b"ticket")
    except (ValueError, KeyError, TypeError, RecursionError, struct.error, OSError, subprocess.SubprocessError):
        if not session.closed:
            try:
                channel.send(b"refused")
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


def main():
    if len(sys.argv) != 4:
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
