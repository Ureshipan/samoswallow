"""CONNECT-only relay for package registries on the isolated build subnet."""

import ipaddress
import select
import socket
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

REGISTRIES = {
    "registry-1.docker.io",
    "auth.docker.io",
    "production.cloudflare.docker.com",
    "production.cloudfront.docker.com",
    "ghcr.io",
    "pkg-containers.githubusercontent.com",
    "registry.npmjs.org",
    "pypi.org",
    "files.pythonhosted.org",
    "deb.debian.org",
    "security.debian.org",
    "dl-cdn.alpinelinux.org",
    "proxy.golang.org",
    "sum.golang.org",
    "storage.googleapis.com",
    "index.crates.io",
    "static.crates.io",
}
SUFFIX = (".r2.cloudflarestorage.com",)


class Proxy(BaseHTTPRequestHandler):
    def log_message(self, *args):
        pass

    def do_CONNECT(self):
        host, _, port = self.path.rpartition(":")
        if port != "443" or not (host in REGISTRIES or host.endswith(SUFFIX)):
            if host.isascii() and len(host) < 254:
                print("Registry domain denied:", ascii(host), flush=True)
            return self.send_error(403)
        try:
            addresses = socket.getaddrinfo(host, 443, type=socket.SOCK_STREAM)
            if not addresses or any(
                not ipaddress.ip_address(a[4][0]).is_global for a in addresses
            ):
                return self.send_error(403)
            for family, kind, proto, _, addr in addresses:
                upstream = socket.socket(family, kind, proto)
                try:
                    upstream.settimeout(8)
                    upstream.connect(addr)
                    break
                except OSError:
                    upstream.close()
            else:
                return self.send_error(502)
            with upstream:
                self.send_response_only(200)
                self.end_headers()
                while True:
                    readable, _, _ = select.select(
                        [self.connection, upstream], [], [], 60
                    )
                    if not readable:
                        return
                    for src in readable:
                        data = src.recv(65536)
                        if not data:
                            return
                        (
                            upstream if src is self.connection else self.connection
                        ).sendall(data)
        except OSError:
            return


if __name__ == "__main__":
    ThreadingHTTPServer(("127.0.0.1", 18696), Proxy).serve_forever()
