"""Serve the tutorial viewer and its two same-origin Control WebSockets."""
from __future__ import annotations

import argparse
import functools
import http.server
import select
import socket
import time
from pathlib import Path


WS_PATHS = frozenset({"/api/v1/ws/events", "/api/v1/ws/control"})
WS_HEADERS = ("Host", "Origin", "Sec-WebSocket-Key", "Sec-WebSocket-Version",
              "Sec-WebSocket-Protocol", "Authorization", "Cookie", "User-Agent")


class ViewerServer(http.server.ThreadingHTTPServer):
    def __init__(self, address: tuple[str, int], handler, control_port: int):
        if address[0] != "127.0.0.1":
            raise ValueError("the Control relay must bind to IPv4 loopback")
        super().__init__(address, handler)
        self.control_port = control_port


class ViewerHandler(http.server.SimpleHTTPRequestHandler):
    # Do not buffer bytes after the WebSocket handshake in the HTTP reader.
    rbufsize = 0

    def do_GET(self) -> None:
        if self.path not in WS_PATHS:
            if self.path.startswith("/api/"):
                self.send_error(404)
            else:
                super().do_GET()
            return

        port = self.server.server_port
        host = self.headers.get_all("Host", [])
        if len(host) != 1 or host[0] not in {f"127.0.0.1:{port}", f"localhost:{port}"}:
            self.send_error(403, "viewer host is not loopback")
            return
        if self.headers.get_all("Origin", []) != [f"http://{host[0]}"]:
            self.send_error(403, "viewer WebSockets require the same origin")
            return
        if ([value.lower() for value in self.headers.get_all("Upgrade", [])] != ["websocket"]
                or len(self.headers.get_all("Sec-WebSocket-Key", [])) != 1
                or self.headers.get_all("Sec-WebSocket-Version", []) != ["13"]
                or self.headers.get("Transfer-Encoding") is not None
                or self.headers.get("Content-Length") is not None):
            self.send_error(400, "invalid WebSocket handshake")
            return

        lines = [f"GET {self.path} HTTP/1.1", "Connection: Upgrade", "Upgrade: websocket"]
        for name in WS_HEADERS:
            values = self.headers.get_all(name, [])
            if len(values) > 1 or any(any(ord(c) < 32 or ord(c) == 127 for c in value) for value in values):
                self.send_error(400, "invalid WebSocket header")
                return
            for value in values:
                lines.append(f"{name}: {value}")
        request = ("\r\n".join(lines) + "\r\n\r\n").encode("latin-1")
        # Preserve Host, Origin and any auth headers. This relay doesn't
        # authenticate a caller or widen the Control API's Origin policy.
        self.close_connection = True
        try:
            upstream = socket.create_connection(("127.0.0.1", self.server.control_port), timeout=3)
        except OSError:
            self.send_error(502, "Control is unavailable")
            return
        with upstream:
            try:
                upstream.sendall(request)
                self.connection.settimeout(3)
                # Relay client bytes only after an actual upgrade. A refused
                # handshake must never become a general HTTP tunnel.
                response = bytearray()
                deadline = time.monotonic() + 3
                while b"\r\n\r\n" not in response:
                    remaining = deadline - time.monotonic()
                    if remaining <= 0 or len(response) >= 16384:
                        self.send_error(502, "Control handshake did not complete")
                        return
                    upstream.settimeout(remaining)
                    data = upstream.recv(4096)
                    if not data:
                        self.send_error(502, "Control closed before the handshake")
                        return
                    response.extend(data)
                status = response.split(b"\r\n", 1)[0].split(b" ", 2)
                if status[:2] != [b"HTTP/1.1", b"101"]:
                    code = int(status[1]) if len(status) > 1 and status[1].isdigit() and len(status[1]) == 3 else 502
                    self.send_error(code if 400 <= code <= 599 else 502, "Control rejected the WebSocket handshake")
                    return
                self.connection.sendall(response)
                upstream.settimeout(3)
                while True:
                    ready, _, _ = select.select((self.connection, upstream), (), ())
                    for sender in ready:
                        data = sender.recv(65536)
                        if not data:
                            return
                        receiver = upstream if sender is self.connection else self.connection
                        receiver.sendall(data)
            except OSError:
                return


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--port", type=int, required=True)
    parser.add_argument("--control-port", type=int, required=True)
    args = parser.parse_args()
    if not 1 <= args.control_port <= 65535 or args.port == args.control_port:
        parser.error("Control must use a distinct, valid port")
    handler = functools.partial(ViewerHandler, directory=str(Path(__file__).resolve().parent))
    with ViewerServer(("127.0.0.1", args.port), handler, args.control_port) as server:
        server.serve_forever()


if __name__ == "__main__":
    main()
