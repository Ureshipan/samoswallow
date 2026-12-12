"""Small trusted HTTP entry container managed by the regular samoswallow lifecycle."""

import pathlib
import select
import socket
import socketserver
import threading
import time

REV = pathlib.Path("/revision").read_text().strip()
ready = threading.Event()


def connect(kind):
    s = socket.socket(socket.AF_UNIX)
    try:
        s.settimeout(180)
        s.connect("/project/bridge/bus.sock")
        s.sendall((kind + " " + REV + "\n").encode())
        file = s.makefile("rb", buffering=0)
        if file.readline(16) != b"OK\n":
            raise OSError("runner unavailable")
        file.close()
        s.settimeout(None)
        return s
    except Exception:
        s.close()
        raise


def lease():
    while True:
        try:
            with connect("L") as controller:
                ready.set()
                while controller.recv(128):
                    pass
        except OSError:
            pass
        finally:
            ready.clear()
        time.sleep(1)


class Relay(socketserver.BaseRequestHandler):
    def handle(self):
        try:
            if not ready.is_set():
                raise OSError()
            with connect("H") as upstream:
                while True:
                    readable, _, _ = select.select(
                        [self.request, upstream], [], [], 120
                    )
                    if not readable:
                        return
                    for src in readable:
                        data = src.recv(65536)
                        if not data:
                            return
                        (upstream if src is self.request else self.request).sendall(
                            data
                        )
        except OSError:
            try:
                self.request.sendall(
                    b"HTTP/1.1 503 Service Unavailable\r\nConnection: close\r\nContent-Length: 0\r\n\r\n"
                )
            except OSError:
                pass


class Server(socketserver.ThreadingTCPServer):
    allow_reuse_address = True
    daemon_threads = True
    slots = threading.BoundedSemaphore(48)

    def process_request(self, connection, address):
        if not self.slots.acquire(blocking=False):
            self.shutdown_request(connection)
            return
        try:
            super().process_request(connection, address)
        except Exception:
            self.slots.release()
            raise

    def process_request_thread(self, connection, address):
        try:
            super().process_request_thread(connection, address)
        finally:
            self.slots.release()


if __name__ == "__main__":
    threading.Thread(target=lease, daemon=True).start()
    with Server(("0.0.0.0", 8080), Relay) as server:
        server.serve_forever()
