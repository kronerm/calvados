"""Use the real curl client against a private, loopback-only TLS fixture."""

import http.server
import ssl
import subprocess
import tempfile
import threading
import unittest
from contextlib import contextmanager
from pathlib import Path
from unittest.mock import patch

import apple_tss
from daemon_signer import _check_runtime


class Fixture(http.server.BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"

    def handle(self):
        try:
            super().handle()
        except (BrokenPipeError, ConnectionResetError, ssl.SSLError):
            pass  # The client may reject our certificate before sending HTTP.

    def do_POST(self):
        body = self.rfile.read(int(self.headers["Content-Length"]))
        self.server.requests.append((self.path, body))
        self.send_response(self.server.code)
        if self.server.code == 302:
            self.send_header("Location", "/elsewhere")
        self.send_header("Transfer-Encoding", "chunked")
        self.send_header("Connection", "close")
        self.end_headers()
        try:
            if self.server.reply:
                self.wfile.write(f"{len(self.server.reply):x}\r\n".encode())
                self.wfile.write(self.server.reply)
                self.wfile.write(b"\r\n")
            self.wfile.write(b"0\r\n\r\n")
        except OSError:
            pass  # The size-limit test closes the socket during the write.

    def log_message(self, fmt, *args):
        pass


@contextmanager
def local_tss():
    with tempfile.TemporaryDirectory() as tmp:
        key, cert = (Path(tmp) / n for n in ("key", "cert"))
        subprocess.run(["openssl", "req", "-config", "/dev/null", "-x509", "-newkey", "ec", "-pkeyopt",
                        "ec_paramgen_curve:prime256v1", "-nodes", "-days", "1",
                        "-subj", "/CN=tss.test", "-addext", "subjectAltName=DNS:tss.test,IP:127.0.0.1",
                        "-keyout", key, "-out", cert], check=True, capture_output=True)
        with http.server.ThreadingHTTPServer(("127.0.0.1", 0), Fixture) as server:
            context = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
            context.load_cert_chain(cert, key)
            server.socket = context.wrap_socket(server.socket, server_side=True)
            server.requests = []
            server.code = 200
            server.reply = b"fixture response"
            thread = threading.Thread(target=server.serve_forever, kwargs={"poll_interval": 0.05})
            thread.start()
            try:
                yield server, cert
            finally:
                server.shutdown()
                thread.join()


class AppleTransport(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.server, cls.cert = cls.enterClassContext(local_tss())

    def test_pki_root_fingerprint(self):
        apple_tss.check_apple_root()

    def test_preflight_rejects_wrong_or_extra_certificate(self):
        apple = apple_tss._APPLE_ROOT.read_bytes()
        other = self.cert.read_bytes()
        with tempfile.TemporaryDirectory() as tmp:
            path = Path(tmp) / "root.pem"
            for pem in (other, apple + other, b"broken"):
                with self.subTest(length=len(pem)), patch.object(apple_tss, "_APPLE_ROOT", path):
                    path.write_bytes(pem)
                    with patch("daemon_signer.subprocess.run") as run:
                        self.assertEqual(_check_runtime(Path(__file__)), 3)
                        run.assert_not_called()

    def setUp(self):
        self.server.code = 200
        self.server.reply = b"fixture response"
        self.server.requests = []

    def post(self, host="tss.test", trusted=True):
        run = subprocess.run
        port = self.server.server_port

        def loopback(argv, **kwargs):
            self.assertEqual(argv[-1], "https://gs.apple.com/TSS/controller?action=2")
            self.assertEqual(argv[1], "--disable")
            self.assertEqual(kwargs["env"], {})
            local = ["--resolve", f"{host}:{port}:127.0.0.1"]
            if trusted:
                local.extend(["--cacert", str(self.cert)])
            url = f"https://{host}:{port}/TSS/controller?action=2"
            return run([*argv[:-1], *local, url], **kwargs)

        with patch.object(apple_tss.subprocess, "run", side_effect=loopback):
            return apple_tss.post_request(b"fixture request")

    def test_authenticated_response(self):
        self.assertEqual(self.post(), b"fixture response")
        self.assertEqual(self.server.requests, [("/TSS/controller?action=2", b"fixture request")])

    def test_rejects_wrong_hostname_and_untrusted_certificate_before_post(self):
        for kwargs in ({"host": "other.test"}, {"trusted": False}):
            with self.subTest(kwargs=kwargs), self.assertRaises(ValueError):
                self.post(**kwargs)
        self.assertEqual(self.server.requests, [])

    def test_redirect_is_not_followed_and_error_body_is_private(self):
        for code in (302, 403):
            self.server.code = code
            with self.subTest(code=code), self.assertRaisesRegex(ValueError, f"HTTP {code}"):
                self.post()
        self.assertEqual(len(self.server.requests), 2)

    def test_rejects_empty_and_oversized_streamed_responses(self):
        for size in (0, apple_tss._LIMIT + 1):
            self.server.reply = b"x" * size
            with self.subTest(size=size), self.assertRaises(ValueError):
                self.post()

    def test_invalid_input_never_starts_curl_and_timeout_is_redacted(self):
        with patch.object(apple_tss.subprocess, "run") as run:
            for body in (b"", "invalid", b"x" * (apple_tss._LIMIT + 1)):
                with self.assertRaises(ValueError):
                    apple_tss.post_request(body)
            run.assert_not_called()
            run.side_effect = subprocess.TimeoutExpired("sensitive diagnostic", 30)
            with self.assertRaisesRegex(ValueError, "^Apple TSS HTTPS request timed out$"):
                apple_tss.post_request(b"fixture")
            run.assert_called_once()
