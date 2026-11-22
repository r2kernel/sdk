from __future__ import annotations

import contextlib
import functools
import http.client
import socket
import socketserver
import sys
import threading
import unittest
from pathlib import Path
from queue import Queue


FRONTEND = Path(__file__).resolve().parents[1] / "frontend"
sys.path.insert(0, str(FRONTEND))
from viewer_server import ViewerHandler, ViewerServer  # noqa: E402


@contextlib.contextmanager
def serving(server):
    worker = threading.Thread(target=server.serve_forever, daemon=True)
    worker.start()
    try:
        yield server.server_address[1]
    finally:
        server.shutdown()
        server.server_close()
        worker.join()


class ViewerServerTests(unittest.TestCase):
    def test_only_same_origin_viewer_websockets_reach_control(self) -> None:
        received = Queue()

        class Control(socketserver.StreamRequestHandler):
            def handle(self):
                lines = []
                while line := self.rfile.readline():
                    if line == b"\r\n":
                        break
                    lines.append(line)
                request = b"".join(lines)
                received.put(request)
                if request.startswith(b"GET /api/v1/ws/events "):
                    self.wfile.write(b"HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\n\r\n")
                    return
                self.wfile.write(b"HTTP/1.1 101 Switching Protocols\r\n\r\n")
                self.wfile.write(self.rfile.read(4))

        handler = functools.partial(ViewerHandler, directory=str(FRONTEND))
        with serving(socketserver.ThreadingTCPServer(("127.0.0.1", 0), Control)) as upstream:
            with serving(ViewerServer(("127.0.0.1", 0), handler, upstream)) as port:
                host = f"127.0.0.1:{port}"
                headers = {"Host": host, "Origin": f"http://{host}", "Connection": "Upgrade", "Upgrade": "websocket",
                           "Sec-WebSocket-Key": "dGhlIHNhbXBsZSBub25jZQ==", "Sec-WebSocket-Version": "13"}
                for path, request, status in [
                    ("/api/v1/control/status", headers, 404),
                    ("/api/v1/ws/events", {**headers, "Origin": "https://unrelated.invalid"}, 403),
                    ("/api/v1/ws/control", {**headers, "Host": f"rebind.invalid:{port}"}, 403),
                    ("/api/v1/ws/events", {**headers, "Content-Length": "0"}, 400),
                ]:
                    with contextlib.closing(http.client.HTTPConnection("127.0.0.1", port, timeout=3)) as client:
                        client.request("GET", path, headers=request)
                        self.assertEqual(client.getresponse().status, status)
                self.assertTrue(received.empty())
                with contextlib.closing(http.client.HTTPConnection("127.0.0.1", port, timeout=3)) as client:
                    client.request("GET", "/api/v1/ws/events", headers=headers)
                    self.assertEqual(client.getresponse().status, 403)
                    self.assertIn(b"GET /api/v1/ws/events", received.get(timeout=3))
                with socket.create_connection(("127.0.0.1", port), timeout=3) as client:
                    lines = ["GET /api/v1/ws/control HTTP/1.1", *(f"{k}: {v}" for k, v in headers.items()),
                             "Authorization: Bearer test-only", "X-Forwarded-For: 203.0.113.7"]
                    client.sendall(("\r\n".join(lines) + "\r\n\r\n").encode())
                    with client.makefile("rb") as answer:
                        self.assertIn(b"101", answer.readline())
                        self.assertEqual(answer.readline(), b"\r\n")
                        client.sendall(b"test")
                        self.assertEqual(answer.read(4), b"test")
                    forwarded = received.get(timeout=3)
                    self.assertIn(f"Host: {host}\r\n".encode(), forwarded)
                    self.assertIn(f"Origin: http://{host}\r\n".encode(), forwarded)
                    self.assertIn(b"Authorization: Bearer test-only", forwarded)
                    self.assertNotIn(b"X-Forwarded-For", forwarded)

    def test_refuses_nonloopback_bind(self) -> None:
        with self.assertRaisesRegex(ValueError, "loopback"):
            ViewerServer(("0.0.0.0", 0), ViewerHandler, 8001)
