"""Exercise the installed runner against a separate loopback samoswallow and Caddy."""

import argparse
import hashlib
import http.client
import json
import os
from pathlib import Path
import sys
import time
from urllib.parse import urlsplit
import uuid
from ntfy_stack import files

parser = argparse.ArgumentParser(description=__doc__)
parser.add_argument("--panel-port", type=int, required=True)
parser.add_argument("--http-port", type=int, required=True)
args = parser.parse_args()
if args.panel_port in (5066, 80, 443) or args.http_port in (80, 443):
    parser.error("Use a dedicated loopback test instance with base domain studio.test")
root = Path.home() / ".local/share/samos-studio"
os.environ.update(
    STUDIO_ROOT=str(root),
    STUDIO_SWALLOW_URL=f"http://127.0.0.1:{args.panel_port}",
    STUDIO_BASE_DOMAIN="studio.test",
)
sys.path.insert(0, str(Path.home() / ".local/share/samos-runtime/studio"))
import compose_engine as e

p, r, r2 = (uuid.uuid4().hex for _ in range(3))
topic = "persist-" + p[:12]
print("Fixture project", p, flush=True)


def req(method, path, body=None, headers=None):
    c = http.client.HTTPConnection("127.0.0.1", args.http_port, timeout=18)
    try:
        c.request(
            method,
            path,
            body,
            dict({"Host": "samos-" + p + ".studio.test"}, **(headers or {})),
        )
        z = c.getresponse()
        return z.status, dict((k.lower(), v) for k, v in z.getheaders()), z.read()
    finally:
        c.close()


def deploy(ver, rev):
    x = e.operate("deploy", p, rev, files(ver))
    print("deploy", ver, x["build"], flush=True)
    return x


def assert_content(ver):
    status, h, b = req("GET", "/" + topic + "/json?poll=1")
    assert (
        status == 200
        and h.get("x-studio-version") == ver
        and msg in b
        and entry["id"].encode() in b
    ), (status, h, b[:256])
    status, h, b = req("GET", download)
    assert status == 200 and b == blob, (status, len(b))
    print("message and attachment", ver, hashlib.sha256(b).hexdigest(), flush=True)


e.operate("check", p, r, files())
assert e.operate("test", p, r, files())["passed"]
a = deploy("one", r)
print("public path health", req("GET", "/v1/health"), flush=True)
msg = b"Samos Compose persistence acceptance"
blob = os.urandom(3200)
status, _, data = req("POST", "/" + topic, msg)
assert status == 200, (status, data[:512])
entry = json.loads(data)
status, _, data = req("PUT", "/" + topic, blob, {"Filename": "fixture.bin"})
assert status == 200, (status, data[:512])
download = urlsplit(json.loads(data)["attachment"]["url"]).path
assert_content("one")
isolation = e.operate("probe", p, r, files(), "/" + topic + "/json?poll=1")
assert isolation["status"] == 200 and entry["id"] not in isolation["body"]
print("dev/live isolation passed", flush=True)
b = deploy("two", r2)
assert_content("two")
panel = e.Panel()
active = next(
    i
    for i in panel.call("/api/apps/" + str(a["app"]) + "/instances")
    if i["status"] == "running" and i["build_id"] == b["build"]
)
panel.call("/api/instances/" + str(active["id"]) + "/stop", {})
for _ in range(20):
    if not e.guest(p, r2, "status", "live")["revision"]:
        break
    time.sleep(1)
else:
    raise AssertionError("Native stop did not stop guest")
print("native stop verified", flush=True)
panel.call("/api/builds/" + str(a["build"]) + "/rollback", {})
assert_content("one")
assert e.guest(p, r, "status", "live")["revision"] == r
e.operate("stop", p, r, files())
e.operate("stop-preview", p, r, files())
print("normal stop, completed", flush=True)
