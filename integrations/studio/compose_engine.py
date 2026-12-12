"""samoswallow Compose adapter. Only the guest executes project Dockerfiles and Compose."""

import fcntl
import json
import os
from pathlib import Path
import re
import select
import shutil
import socket
import socketserver
import subprocess
import threading
import time
from http.cookiejar import CookieJar
from urllib import parse, request

ROOT = Path(os.environ["STUDIO_ROOT"])
NATIVE = ROOT / "native"
SOURCE = NATIVE / "sources"
ID = re.compile("[a-f0-9]{32}")
API = os.environ.get("STUDIO_SWALLOW_URL", "http://127.0.0.1:5066")
BASE_DOMAIN = os.environ.get("STUDIO_BASE_DOMAIN", "gauter.ru")
GIT_PORT = int(os.environ.get("STUDIO_GIT_PORT", "18697"))


def ssh(*args):
    d = ROOT / "guest"
    return [
        "/usr/bin/ssh",
        "-F",
        "/dev/null",
        "-T",
        "-p",
        "18695",
        "-i",
        str(d / "key"),
        "-o",
        "IdentitiesOnly=yes",
        "-o",
        "BatchMode=yes",
        "-o",
        "StrictHostKeyChecking=yes",
        "-o",
        "UserKnownHostsFile=" + str(d / "known_hosts"),
        "-o",
        "ConnectTimeout=6",
        "-o",
        "ControlMaster=auto",
        "-o",
        "ControlPersist=120",
        "-o",
        "ControlPath=" + str(d / "mux"),
        *args,
    ]


def guest(project, rev, op, lane="dev", **kwargs):
    if not ID.fullmatch(project) or not ID.fullmatch(rev):
        raise ValueError("Invalid revision")
    data = json.dumps(
        dict(project=project, rev=rev, op=op, lane=lane, **kwargs)
    ).encode()
    r = subprocess.run(
        ssh("root@127.0.0.1", "python3 /usr/local/bin/studio-workload"),
        input=data,
        capture_output=True,
        timeout=1500,
    )
    if not r.stdout:
        raise ValueError(
            "Compose guest unreachable: " + r.stderr.decode(errors="replace")[-250:]
        )
    out = json.loads(r.stdout)
    if r.returncode or "error" in out:
        raise ValueError(out.get("error", "Guest command failed"))
    return out


class Panel:
    def __init__(self):
        self.http = request.build_opener(
            request.ProxyHandler({}), request.HTTPCookieProcessor(CookieJar())
        )
        self.http.open(
            API + "/login",
            parse.urlencode(
                {"password": (ROOT / "ingress.password").read_text().strip()}
            ).encode(),
            timeout=30,
        ).close()

    def call(self, path, data=None):
        req = request.Request(
            API + path,
            data=None if data is None else json.dumps(data).encode(),
            headers={"Content-Type": "application/json"},
        )
        with self.http.open(req, timeout=400) as r:
            raw = r.read()
            return json.loads(raw) if raw else {}

    def project(self, ident, root, repo):
        domain = "samos-" + ident
        expected = {
            "name": "studio-" + ident,
            "domain": domain,
            "repo_url": repo,
            "default_branch": "main",
            "data_dir": str(root),
            "mount_path": "/project",
        }
        existing = [
            a
            for a in self.call("/api/apps")
            if a["domain"] == domain or a["name"] == expected["name"]
        ]
        if not existing:
            return self.call("/api/apps", expected)["id"]
        if len(existing) != 1 or any(
            existing[0].get(k) != v for k, v in expected.items()
        ):
            raise ValueError("Native project settings conflict")
        return existing[0]["id"]


def gateway_repo(project, rev, health):
    if not health.startswith("/") or not re.fullmatch(r"/[A-Za-z0-9_/?.=&%-]*", health):
        raise ValueError("Invalid health path")
    repo = SOURCE / project
    repo.mkdir(parents=True, exist_ok=True)

    def git(*args):
        return subprocess.run(
            [
                "git",
                "-C",
                str(repo),
                "-c",
                "core.hooksPath=/dev/null",
                "-c",
                "user.name=Samos Studio",
                "-c",
                "user.email=samos@localhost",
                *args,
            ],
            capture_output=True,
            check=True,
        )

    if not (repo / ".git").exists():
        git("init", "-b", "main")
    (repo / ".git/git-daemon-export-ok").touch()
    shutil.copyfile(
        Path(__file__).with_name("guest") / "native_relay.py", repo / "relay.py"
    )
    (repo / "revision").write_text(rev)
    (repo / "Dockerfile").write_text(
        "FROM samos-studio-base:python\nCOPY revision relay.py /\nRUN chmod 0444 /revision /relay.py\nUSER "
        + str(os.getuid())
        + ":"
        + str(os.getgid())
        + '\nCMD ["python","-IB","/relay.py"]\n'
    )
    (repo / "swallow.yaml").write_text(
        "name: studio-"
        + project
        + "\ndockerfile: ./Dockerfile\ndomain: samos-"
        + project
        + '\nports:\n  - container: 8080\nresources:\n  cpu: "0.5"\n  memory: "96m"\nhealthcheck:\n  path: '
        + json.dumps(health)
        + "\n"
    )
    git("add", "--", "revision", "Dockerfile", "relay.py", "swallow.yaml")
    if git("diff", "--cached", "--name-only").stdout.strip():
        git("commit", "-m", "Activate " + rev)
    return "git://127.0.0.1:" + str(GIT_PORT) + "/" + project


def project_root(project):
    return ROOT / "persistent" / project / "live"


def allowed(project, rev):
    return (NATIVE / "allowed" / project / rev).is_file()


def operate(op, project, rev, files, path="/"):
    if not ID.fullmatch(project) or not ID.fullmatch(rev):
        raise ValueError("Invalid identity")
    if op in ("check", "diagnose", "deploy"):
        report = guest(project, rev, "diagnose", files=files)
        if op == "diagnose" or not report["passed"]:
            return report
        stage = "build"
        try:
            meta = guest(project, rev, "prepare", files=files)
            stage = "readiness" if op == "check" else "deploy"
            result = (
                guest(project, rev, "activate")
                if op == "check"
                else publish(project, rev, meta)
            )
        except (ValueError, OSError, subprocess.SubprocessError) as exc:
            log = str(exc)[-4500:]
            hint = "Inspect the operation log for this revision."
            if stage == "build" and "gyp" in log and "Python" in log:
                hint = "A native Node dependency needs node-gyp and a Python build toolchain in the build image."
            report["diagnostics"].append(
                {"severity": "error", "code": stage + ".failed", "message": hint}
            )
            return {**report, "passed": False, "error": log}
        return {**report, **result}
    if op == "status":
        return {k: guest(project, rev, "status", k) for k in ("dev", "live")}
    if op in ("logs", "live-logs", "test", "probe", "stop-preview"):
        return guest(
            project,
            rev,
            {"stop-preview": "stop", "live-logs": "logs"}.get(op, op),
            "live" if op == "live-logs" else "dev",
            path=path,
        )
    if op == "stop":
        panel = Panel()
        app = json.loads((NATIVE / "apps" / project).read_text())
        state = guest(project, rev, "status", "live")
        if state["revision"] and state["revision"] != rev:
            raise ValueError("Live revision changed")
        for instance in panel.call(f"/api/apps/{app}/instances"):
            if instance["status"] == "running":
                panel.call("/api/instances/" + str(instance["id"]) + "/stop", {})
        return guest(project, rev, "stop", "live")
    raise ValueError("Unknown action")


def publish(project, rev, meta):
    repo = gateway_repo(project, rev, meta["health"])
    root = project_root(project)
    (root / "bridge").mkdir(parents=True, exist_ok=True)
    panel = Panel()
    app = panel.project(project, root, repo)
    (NATIVE / "apps").mkdir(exist_ok=True)
    (NATIVE / "apps" / project).write_text(json.dumps(app))
    receipt = NATIVE / "allowed" / project / rev
    receipt.parent.mkdir(parents=True, exist_ok=True)
    receipt.touch()
    deadline = time.monotonic() + 12
    while not (root / "bridge/bus.sock").exists() and time.monotonic() < deadline:
        time.sleep(0.2)
    if not (root / "bridge/bus.sock").exists():
        raise ValueError("Native release controller offline")
    # When a candidate relay exits during readiness, its lease also closes.
    # Let the publishing request finish restoring data before processing stops.
    with (root / "bridge" / "release.lock").open("a") as guard:
        fcntl.flock(guard, fcntl.LOCK_EX)
        previous = guest(project, rev, "status", "live")["revision"]
        guest(project, rev, "activate", "live")
        try:
            deployed = panel.call(f"/api/apps/{app}/deploy", {})
        except Exception:
            if previous != rev:
                guest(project, rev, "revert", "live")
            raise
    return {
        "state": "ready",
        "revision": rev,
        "app": app,
        "build": deployed["build_id"],
        "url": "https://samos-" + project + "." + BASE_DOMAIN + "/",
    }


class Session(socketserver.StreamRequestHandler):
    def handle(self):
        controller = self.server
        project = controller.project
        try:
            kind, rev = self.rfile.readline(80).decode().strip().split()
            if (
                kind not in ("L", "H")
                or not ID.fullmatch(rev)
                or not allowed(project, rev)
            ):
                return
            if kind == "L":
                with controller.lock:
                    if not controller.leases.get(rev):
                        guest(project, rev, "activate", "live")
                    controller.leases[rev] = controller.leases.get(rev, 0) + 1
                try:
                    self.wfile.write(b"OK\n")
                    while self.connection.recv(128):
                        pass
                finally:
                    with controller.lock:
                        controller.leases[rev] -= 1
                    time.sleep(3)
                    with controller.lock:
                        if not controller.leases.get(rev):
                            try:
                                with (
                                    project_root(project) / "bridge" / "release.lock"
                                ).open("a") as guard:
                                    fcntl.flock(guard, fcntl.LOCK_SH | fcntl.LOCK_NB)
                                    guest(project, rev, "stop", "live")
                            except (OSError, ValueError, subprocess.SubprocessError):
                                pass
                return
            address = json.loads((project_root(project) / "endpoint.json").read_text())
            if address.get("revision") != rev or not re.fullmatch(
                r"/var/run/docker/netns/[a-f0-9]+", address.get("sandbox", "")
            ):
                return
            local, remote = socket.socketpair()
            with (
                local,
                remote,
                subprocess.Popen(
                    ssh(
                        "root@127.0.0.1",
                        f"exec nsenter -n{address['sandbox']} nc 127.0.0.1 {int(address['port'])}",
                    ),
                    stdin=remote,
                    stdout=remote,
                    stderr=None,
                ) as child,
            ):
                remote.close()
                try:
                    self.wfile.write(b"OK\n")
                    while True:
                        readable, _, _ = select.select(
                            [self.connection, local], [], [], 120
                        )
                        if not readable:
                            return
                        for src in readable:
                            data = src.recv(65536)
                            if not data:
                                return
                            destination = (
                                local if src is self.connection else self.connection
                            )
                            destination.sendall(data)
                finally:
                    child.terminate()
        except (OSError, ValueError, subprocess.SubprocessError) as exc:
            print("Studio bridge:", type(exc).__name__, str(exc)[:240], flush=True)
            return


class Controller(socketserver.ThreadingUnixStreamServer):
    daemon_threads = True
    slots = threading.BoundedSemaphore(128)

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


def serve():
    hosts = {}
    while True:
        for record in (NATIVE / "apps").glob("*"):
            project = record.name
            if not ID.fullmatch(project) or project in hosts:
                continue
            path = project_root(project) / "bridge/bus.sock"
            path.parent.mkdir(parents=True, exist_ok=True)
            path.unlink(missing_ok=True)
            server = Controller(str(path), Session)
            server.project = project
            server.leases = {}
            server.lock = threading.Lock()
            hosts[project] = server
            threading.Thread(target=server.serve_forever, daemon=True).start()
        time.sleep(0.5)


if __name__ == "__main__":
    serve()
