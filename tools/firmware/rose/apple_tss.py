"""HTTPS transport for an already validated Rap request from the current session."""

import fcntl
import hashlib
import os
import ssl
import subprocess
from pathlib import Path


_ENDPOINT = "https://gs.apple.com/TSS/controller?action=2"
_APPLE_ROOT = Path(__file__).with_name("apple-root.pem").resolve()
_APPLE_ROOT_SHA256 = "b0b1730ecbc7ff4505142c49f1295e6eda6bcaed7e2c68c5be91b5a11001f024"
_LIMIT = 1 << 20


def check_apple_root():
    """Reject the wrong CA or a combined bundle before starting the relay."""
    pem = _APPLE_ROOT.read_text(encoding="ascii")
    if pem.count("-----BEGIN ") != 1:
        raise ValueError("expected a single certificate")
    der = ssl.PEM_cert_to_DER_cert(pem)
    if hashlib.sha256(der).hexdigest() != _APPLE_ROOT_SHA256:
        raise ValueError("unexpected Apple root certificate")
    ssl.SSLContext(ssl.PROTOCOL_TLS_CLIENT).load_verify_locations(cadata=pem)


def post_request(request: bytes) -> bytes:
    """Return one HTTP 200 response body. The caller must check TSS status and ticket."""
    if not isinstance(request, bytes) or not 0 < len(request) <= _LIMIT:
        raise ValueError("invalid TSS request size or type")

    # Keep both the plist and the response out of argv and the filesystem.
    # A sealed Linux memfd also bounds chunked output with older curl versions.
    flags = os.MFD_CLOEXEC | os.MFD_ALLOW_SEALING
    with os.fdopen(os.memfd_create("tss-response", flags), "w+b") as output:
        os.ftruncate(output.fileno(), _LIMIT)
        fcntl.fcntl(output, fcntl.F_ADD_SEALS, fcntl.F_SEAL_GROW)
        command = [
            "/usr/bin/curl", "--disable", "--silent", "--proto", "=https",
            "--noproxy", "*", "--max-redirs", "0", "--max-time", "25",
            "--max-filesize", str(_LIMIT), "--fail", "--cacert", str(_APPLE_ROOT),
            "--header", "Content-Type: text/xml; charset=utf-8",
            "--header", "Cache-Control: no-cache", "--header", "Expect:",
            "--data-binary", "@-", "--write-out", "%{stderr}%{http_code}", _ENDPOINT,
        ]
        try:
            # The TSS host chains to Apple Root CA. No curlrc, proxy or SSLKEYLOGFILE from
            # the environment may forward or record this device-bound request.
            result = subprocess.run(command, input=request, stdout=output,
                                    stderr=subprocess.PIPE, timeout=30, env={})
        except subprocess.TimeoutExpired:
            raise ValueError("Apple TSS HTTPS request timed out") from None
        if result.returncode or result.stderr != b"200":
            # Never include server-supplied strings or a partial response.
            if (len(result.stderr) == 3 and result.stderr.isdigit()
                    and result.stderr not in (b"000", b"200")):
                raise ValueError(f"TSS transfer failed (HTTP {int(result.stderr)})")
            raise ValueError(f"TSS HTTPS transfer failed (curl {result.returncode})")
        length = output.tell()
        if not 0 < length <= _LIMIT:
            raise ValueError("invalid TSS response length")
        output.seek(0)
        return output.read(length)
