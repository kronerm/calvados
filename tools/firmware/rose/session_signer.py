"""Rap signing for a single controller-owned A3122 transfer.

The connection owner supplies the exact firmware parent ID it offered, and
only events from that connection, decoded from the accompanying wire frame.
It must close this object on any loss of ownership, including a primary switch.
File replay tools deliberately have no entry point that posts to Apple.
"""
import asyncio
import os
import struct
import subprocess

from apple_tss import post_request
from capture_request import Capture, MAX_BYTES
from package import im4m_device_parameters, inspect, rap_request_bytes


class SigningFailure(ValueError):
    """A fixed failure stage; never carry device data across the worker pipe."""

    def __init__(self, stage):
        super().__init__("signing step failed")
        self.stage = stage


def _check_response(client, response):
    # The Rust reader bounds both the wire response and the expanded plist.
    # This worker owns the memfd until the child exits, including on cancellation.
    with os.fdopen(os.memfd_create("rap-response", os.MFD_CLOEXEC), "w+b") as saved:
        saved.write(response)
        saved.flush()
        checked = subprocess.run(
            [client, "firmware", "inspect-rap-response", f"/proc/self/fd/{saved.fileno()}"],
            pass_fds=(saved.fileno(),), stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL, timeout=10)
    if checked.returncode:
        raise ValueError("Apple TSS did not return a valid Rap ticket response")


class CaseSigningSession:
    def __init__(self, archive, parent, builder, client):
        stock, _, self.components = inspect("A3122", archive)
        self.parent = parent
        self.descriptor = struct.pack(">4sHH4IIH", bytes(4), 1, parent, *stock["version"],
                                      stock["superbinary_bytes"], stock["payload_count"])
        self.builder = builder
        self.client = client
        self.offered = self.accepted = self.closed = self.submitted = False
        self.capture = self.body = None

    def close(self):
        self.closed = True
        self.capture = self.body = None

    def observe(self, event, wire):
        """Consume a decoded UARP message on this connection, without sending a frame."""
        if self.closed:
            return
        kind = event["event"]
        route = event.get("endpoint")
        if (kind == "reset" or (kind == "sync" and route in (None, 1))
                or (kind in ("endpoint-added", "endpoint-removed") and event["child"] == 1)):
            self.close()
            return
        if route != 1:
            return
        incoming = event["direction"] == "rx"
        asset = event.get("asset")
        if not incoming and kind == "offer" and asset == self.parent:
            if wire[-30:] != self.descriptor:
                self.close()
            else:
                self.offered = True
            return
        if incoming and kind == "offer-echo" and self.offered and asset == self.parent:
            if wire[-30:] != self.descriptor:
                self.close()
            else:
                self.accepted = True
            return
        if kind == "rescind" and (
                (not incoming and asset in (0xffff, self.parent))
                or (incoming and self.capture and asset in (0xffff, self.capture.asset))):
            self.close()
            return
        if incoming and kind == "processing" and asset == self.parent and event["outcome"] in (1, 2, 3, 4):
            self.close()
            return
        if not self.accepted:
            return
        if incoming and kind == "offer":
            if event.get("tag") != "IM4M":
                if self.capture and asset == self.capture.asset:
                    self.close()
                return
            if (not event["dynamic"] or event["payload_count"] != 1
                    or not 84 <= event["asset_bytes"] <= MAX_BYTES):
                self.close()
                return
            if self.capture and asset != self.capture.asset:
                self.close()
                return
            if self.capture is None:
                self.capture = Capture(1, asset)
        if self.capture and asset == self.capture.asset:
            if self.body is not None or self.submitted:
                # A changed descriptor invalidates even a response already in flight.
                if incoming and kind == "offer" and wire[-30:] != self.capture.descriptor:
                    self.close()
                return
            try:
                self.body = self.capture.observe(event, wire)
            except ValueError:
                self.close()
                raise SigningFailure(b"C") from None

    async def obtain_response(self):
        """Submit a complete offer once. A retired session cannot claim its reply."""
        if self.closed or self.body is None or self.submitted:
            return None
        self.submitted = True
        body, self.body = self.body, None
        try:
            device = im4m_device_parameters(body, self.components, self.parent)
        except Exception:
            raise SigningFailure(b"P") from None
        try:
            try:
                request = await asyncio.to_thread(rap_request_bytes, self.components, device, self.builder)
            except Exception:
                raise SigningFailure(b"B") from None
            if self.closed:
                return None
            try:
                response = await asyncio.to_thread(self._post_if_active, request)
            except Exception:
                raise SigningFailure(b"T") from None
            if self.closed or response is None:
                return None
            try:
                await asyncio.to_thread(_check_response, self.client, response)
            except Exception:
                raise SigningFailure(b"V") from None
            return None if self.closed else response
        except asyncio.CancelledError:
            self.close()
            raise

    def _post_if_active(self, request):
        # The network worker can spend time queued before it starts.
        if self.closed:
            return None
        return post_request(request)
