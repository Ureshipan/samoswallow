"""Compose executor inside the studio guest. Input is a project snapshot, never a host shell."""

import fcntl
import hashlib
import http.client
import json
import ipaddress
import os
import selectors
import signal
from pathlib import Path
import re
import shutil
import subprocess
from decimal import Decimal
import sys
import time
import tempfile
import yaml

BASE = Path("/var/lib/studio")
SHARE = Path("/mnt/studio-files")
ID = re.compile(r"[a-f0-9]{32}")
NAME = re.compile(r"[a-z0-9][a-z0-9_-]{0,62}")
SERVICE_KEYS = set(
    "image build command entrypoint environment working_dir user healthcheck depends_on volumes ports expose restart init labels shm_size mem_limit cpus read_only tmpfs".split()
)
PROXY = "http://10.0.2.100:3128"


def run(*cmd, cwd=None, timeout=240, check=True):
    env = {
        "PATH": "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin",
        "HOME": "/root",
        "COMPOSE_DISABLE_ENV_FILE": "true",
        "DOCKER_BUILDKIT": "0",
    }
    # Builds can be very verbose. Retain a diagnostic tail while draining stdout.
    deadline = time.monotonic() + timeout
    tail = bytearray()
    with (
        subprocess.Popen(
            cmd,
            cwd=cwd,
            env=env,
            stdout=subprocess.PIPE,
            stderr=subprocess.STDOUT,
            start_new_session=True,
        ) as process,
        selectors.DefaultSelector() as streams,
    ):
        streams.register(process.stdout, selectors.EVENT_READ)
        try:
            while True:
                left = deadline - time.monotonic()
                if left <= 0 or not streams.select(left):
                    raise subprocess.TimeoutExpired(cmd, timeout)
                chunk = os.read(process.stdout.fileno(), 65536)
                if not chunk:
                    break
                tail.extend(chunk)
                del tail[:-18000]
            code = process.wait(timeout=max(0, deadline - time.monotonic()))
        finally:
            if process.poll() is None:
                os.killpg(process.pid, signal.SIGKILL)
    out = tail.decode(errors="replace").strip()
    if check and code:
        raise ValueError(out[-4500:] or "Command failed")
    return out, code


def absolute(s):
    if (
        not isinstance(s, str)
        or not re.fullmatch(r"/(?:[A-Za-z0-9_.-]+/?)+", s)
        or ".." in s.split("/")
    ):
        raise ValueError("Invalid container path")
    return s


def local(s):
    if (
        not isinstance(s, str)
        or not s
        or s.startswith("/")
        or ".." in s.split("/")
        or not re.fullmatch(r"[A-Za-z0-9_./-]+", s)
    ):
        raise ValueError("Expected a project-relative path")
    return s


def directory(project, lane):
    return BASE / project / lane


def volume_root(project, lane):
    return directory(project, lane) / "data"


def mount_data(project, lane):
    run("mountpoint", "-q", str(SHARE))
    folder = SHARE / project / lane
    folder.mkdir(parents=True, exist_ok=True)
    target = volume_root(project, lane)
    target.mkdir(parents=True, exist_ok=True)
    if run("mountpoint", "-q", str(target), check=False)[1] == 0:
        return target
    disk = folder / "data.ext4"
    if not disk.exists():
        temp = folder / "data.new"
        with temp.open("wb") as f:
            f.truncate(1024**3)
        run("mkfs.ext4", "-F", "-q", str(temp))
        temp.replace(disk)
    run("mount", "-o", "loop,nodev,nosuid", str(disk), str(target))
    return target


def restore_mounts():
    SHARE.mkdir(parents=True, exist_ok=True)
    if run("mountpoint", "-q", str(SHARE), check=False)[1]:
        run("modprobe", "9pnet_virtio")
        run(
            "mount",
            "-t",
            "9p",
            "-o",
            "trans=virtio,version=9p2000.L,msize=262144,cache=none",
            "studiofiles",
            str(SHARE),
        )
    for disk in SHARE.glob("*/*/data.ext4"):
        lane = disk.parent.name
        project = disk.parent.parent.name
        if lane in ("dev", "live") and ID.fullmatch(project):
            mount_data(project, lane)


def compose(folder, group, *args, **kw):
    return run("docker", "compose", "-p", group, "-f", str(folder), *args, **kw)


def materialize(src, files):
    if (
        not isinstance(files, dict)
        or not files
        or len(files) > 256
        or sum(len(s.encode()) for s in files.values()) > 2 * 1024**2
    ):
        raise ValueError("Source quota exceeded")
    for name, value in files.items():
        local(name)
        if (
            name.startswith("./")
            or name.endswith("/")
            or any(part in ("", ".", "..", ".git") for part in name.split("/"))
        ):
            raise ValueError("Invalid file path")
        path = src / name
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text(value)


def volume_spec(name, volume):
    if isinstance(volume, str):
        parts = volume.split(":")
        if len(parts) == 1:
            target = parts[0]
            origin = "vol-" + hashlib.sha256((name + target).encode()).hexdigest()[:16]
            ro = False
        elif len(parts) in (2, 3) and (len(parts) == 2 or parts[2] in ("ro", "rw")):
            origin, target = parts[:2]
            ro = parts[-1] == "ro"
        else:
            raise ValueError("Invalid mount")
    elif (
        isinstance(volume, dict)
        and not set(volume) - {"type", "source", "target", "read_only"}
        and volume.get("type") in ("volume", "bind")
    ):
        origin, target, ro = (
            volume["source"],
            volume["target"],
            bool(volume.get("read_only")),
        )
    else:
        raise ValueError("Invalid mount options")
    absolute(target)
    local(origin)
    return origin, target, ro


def parse_release(src):
    descriptor = next(
        (
            src / n
            for n in (
                "compose.yaml",
                "compose.yml",
                "docker-compose.yaml",
                "docker-compose.yml",
            )
            if (src / n).is_file()
        ),
        None,
    )
    raw = (
        yaml.safe_load(descriptor.read_text())
        if descriptor
        else {"services": {"web": {"build": ".", "volumes": ["data:/data"]}}}
    )
    if not isinstance(raw, dict) or set(raw) - {
        "name",
        "version",
        "services",
        "volumes",
        "networks",
    }:
        raise ValueError("Unsupported top-level Compose option")
    services = raw.get("services")
    if not isinstance(services, dict) or not 1 <= len(services) <= 8:
        raise ValueError("One to eight services required")
    if any(not isinstance(k, str) or not NAME.fullmatch(k) for k in services):
        raise ValueError("Invalid service name")
    for group in ("volumes", "networks"):
        defs = raw.get(group) or {}
        if not isinstance(defs, dict) or any(
            v and not (group == "networks" and v == {"internal": True})
            for v in defs.values()
        ):
            raise ValueError("Only project-local volumes and networks supported")
    for svc in services.values():
        if not isinstance(svc, dict):
            raise ValueError("Expected service settings")
        if set(svc) - SERVICE_KEYS - {"networks"}:
            raise ValueError(
                "Unsupported service option: "
                + str(set(svc) - SERVICE_KEYS - {"networks"})[:150]
            )
    settings = (
        json.loads((src / "studio.json").read_text())
        if (src / "studio.json").is_file()
        else {}
    )
    web = settings.get("service", "web" if "web" in services else next(iter(services)))
    if web not in services:
        raise ValueError("Unknown HTTP service")
    offers = services[web].get("ports") or services[web].get("expose") or []
    offered = offers[0] if offers else 8080
    if not offers and not descriptor and (src / "Dockerfile").is_file():
        exposed = re.findall(
            r"^\s*EXPOSE\s+(\d+)(?:/tcp)?\s*$",
            (src / "Dockerfile").read_text(),
            flags=re.I | re.M,
        )
        if len(set(exposed)) == 1:
            offered = exposed[0]
    port = int(
        settings.get(
            "port",
            offered.get("target", 8080)
            if isinstance(offered, dict)
            else str(offered).split(":")[-1].split("/")[0],
        )
    )
    health = settings.get("health", "/")
    if (
        not 1 <= port <= 65535
        or not isinstance(health, str)
        or not re.fullmatch(r"/[A-Za-z0-9_/?.=&%-]{0,511}", health)
        or health.startswith("//")
    ):
        raise ValueError("Invalid readiness settings")
    return services, web, port, health, settings


# Only literal database constructors are resolved. Environment, templating and
# generated code need a runtime test. A static observation is advisory.
DB_OPEN = re.compile(
    r"""(?:sqlite3\.connect|new\s+(?:DatabaseSync|Database)|sqlite3\.Database)\s*\(\s*"""
    r"""(?:path\.join\(\s*__dirname\s*,\s*(?P<joined>(?:["'][\w./-]+["']\s*,?\s*)+)\)|["'](?P<literal>[\w./-]+)["'])"""
)


def covering_mount(database_path, mounts):
    parents = (database_path, *database_path.parents)
    return next((target for target in parents if target in mounts), None)


def diagnose(files):
    findings = []

    def report(severity, code, message, **location):
        item = dict(severity=severity, code=code, message=message, **location)
        if len(findings) < 60:
            findings.append(item)
        elif severity == "error":
            for index in range(len(findings) - 1, -1, -1):
                if findings[index]["severity"] == "warning":
                    findings[index] = item
                    break

    with tempfile.TemporaryDirectory() as folder:
        src = Path(folder)
        materialize(src, files)
        try:
            services, web, port, health, settings = parse_release(src)
        except (ValueError, KeyError, TypeError, AttributeError, yaml.YAMLError) as exc:
            report("error", "manifest.invalid", str(exc)[:320])
            return {"passed": False, "diagnostics": findings}
        required = settings.get("storagePaths", {})
        if not isinstance(required, dict) or set(required) - services.keys():
            report(
                "error",
                "storage.configuration",
                "storagePaths must map existing services to lists of absolute paths.",
                file="studio.json",
            )
            required = {}
        test = settings.get("test")
        if test is not None and (
            not isinstance(test, list)
            or not test
            or not all(isinstance(arg, str) for arg in test)
        ):
            report(
                "error",
                "test.invalid",
                "Expected an argument array for the test command.",
                file="studio.json",
            )
            test = None
        for name, service in services.items():
            mounts = {}
            try:
                for volume in service.get("volumes", []):
                    origin, target, ro = volume_spec(name, volume)
                    if Path(target) in mounts:
                        report(
                            "error",
                            "volume.duplicate",
                            f"Duplicate mount target {target}",
                            service=name,
                        )
                    mounts[Path(target)] = ro
            except (KeyError, ValueError, TypeError) as exc:
                report("error", "volume.invalid", str(exc)[:320], service=name)
            try:
                paths = required.get(name, [])
                if not isinstance(paths, list):
                    raise ValueError("Expected a list in storagePaths")
                for path in paths:
                    target = covering_mount(Path(absolute(path)), mounts)
                    if target is None or mounts[target]:
                        report(
                            "error",
                            "storage.required",
                            f"Declared persistent path {path} needs a writable volume.",
                            service=name,
                            file="studio.json",
                        )
            except (TypeError, ValueError) as exc:
                report(
                    "error",
                    "storage.configuration",
                    str(exc),
                    service=name,
                    file="studio.json",
                )
            build = service.get("build")
            if build is None:
                if not service.get("image"):
                    report(
                        "error",
                        "service.no_image",
                        "Service needs an image or a build context.",
                        service=name,
                    )
                continue
            try:
                build = {"context": build} if isinstance(build, str) else build
                context = src / local(build.get("context", "."))
                recipe = context / local(build.get("dockerfile", "Dockerfile"))
                dockerfile = recipe.read_text()
            except (ValueError, AttributeError, OSError, TypeError):
                report(
                    "error",
                    "build.dockerfile",
                    "Build context or Dockerfile is missing or invalid.",
                    service=name,
                )
                continue
            # Map only conventional COPY . . in the final build stage.
            stage = re.split(r"^\s*FROM\s+", dockerfile, flags=re.M | re.I)[-1]
            workdirs = re.findall(r"^\s*WORKDIR\s+(/[-\w./]+)\s*$", stage, re.M | re.I)
            if (
                not workdirs
                or len(set(workdirs)) != 1
                or not re.search(r"^\s*COPY\s+\./?\s+\./?\s*$", stage, re.M | re.I)
            ):
                continue
            workdir = Path(workdirs[0])
            configured_cwd = service.get("working_dir", str(workdir))
            # Docker permits ordinary absolute POSIX working directories, including /.
            # Skip unresolved expressions when estimating relative source paths.
            cwd = (
                Path(configured_cwd)
                if isinstance(configured_cwd, str) and configured_cwd.startswith("/")
                else None
            )
            if (
                name == web
                and test
                and len(test) > 1
                and test[0] in ("node", "python", "python3")
                and re.fullmatch(r"[a-zA-Z0-9_./-]+\.(?:js|cjs|mjs|py)", test[1])
                and cwd
            ):
                script = Path(os.path.normpath(cwd / test[1]))
                if script.is_relative_to(workdir):
                    mapped = context / script.relative_to(workdir)
                    if not mapped.is_file():
                        report(
                            "warning",
                            "test.script_absent",
                            f"Test command references {script}, absent from the source snapshot. Confirm the build creates it.",
                            service=name,
                            file="studio.json",
                        )
            for filename, code in files.items():
                source = src / filename
                if not source.is_relative_to(context) or source.suffix not in (
                    ".js",
                    ".cjs",
                    ".mjs",
                    ".py",
                ):
                    continue
                for match in DB_OPEN.finditer(code):
                    if match["joined"]:
                        dbfile = workdir / source.relative_to(context).parent
                        for part in re.findall(
                            r"""["']([\w./-]+)["']""", match["joined"]
                        ):
                            dbfile /= part
                    else:
                        dbfile = Path(match["literal"])
                        if not dbfile.is_absolute():
                            if cwd is None:
                                continue
                            dbfile = cwd / dbfile
                    if dbfile.suffix.lower() not in (".db", ".sqlite", ".sqlite3"):
                        continue
                    dbfile = Path(os.path.normpath(dbfile))
                    covering = covering_mount(dbfile, mounts)
                    location = dict(
                        service=name,
                        file=filename,
                        line=code.count("\n", 0, match.start()) + 1,
                    )
                    if covering is None:
                        targets = ", ".join(map(str, mounts)) or "(none)"
                        report(
                            "warning",
                            "storage.unmounted",
                            f"SQLite opens {dbfile} outside the configured volumes: {targets}. Verify persistence after recreation.",
                            **location,
                        )
                    elif mounts[covering]:
                        report(
                            "warning",
                            "storage.read_only",
                            f"SQLite opens {dbfile} on a read-only mount. Verify that writes are unnecessary.",
                            **location,
                        )
        if not settings.get("test"):
            report(
                "warning",
                "test.missing",
                "studio.json has no test command. HTTP readiness alone does not verify application behavior.",
            )
    return {
        "passed": all(item["severity"] != "error" for item in findings),
        "endpoint": {"service": web, "port": port, "health": health},
        "diagnostics": findings,
    }


def prepare(project, rev, files):
    directory = BASE / project / "releases" / rev
    lockfile = directory / "release.json"
    if lockfile.exists():
        return json.loads(lockfile.read_text())
    src = directory / "src"
    src.mkdir(parents=True, exist_ok=True)
    materialize(src, files)
    services, web, port, health, settings = parse_release(src)
    frozen = {}
    for name, service in services.items():
        tag = "studio-local/" + project + ":" + rev + "-" + name
        if "build" in service:
            build = service["build"]
            if isinstance(build, str):
                build = {"context": build}
            if not isinstance(build, dict) or set(build) - {
                "context",
                "dockerfile",
                "args",
                "target",
            }:
                raise ValueError("Unsupported build settings")
            context = src / local(build.get("context", "."))
            recipe = context / local(build.get("dockerfile", "Dockerfile"))
            if not recipe.is_file():
                raise ValueError("Missing Dockerfile")
            args = [
                "docker",
                "build",
                "--label",
                "samos.project=" + project,
                "-t",
                tag,
                "-f",
                str(recipe),
            ]
            for k, v in (build.get("args") or {}).items():
                if not re.fullmatch(r"[A-Za-z_][A-Za-z0-9_]*", k) or v is None:
                    raise ValueError("Invalid build argument")
                args += ["--build-arg", k + "=" + str(v)]
            for k in ("HTTP_PROXY", "HTTPS_PROXY", "http_proxy", "https_proxy"):
                args += ["--build-arg", k + "=" + PROXY]
            if build.get("target"):
                args += ["--target", str(build["target"])]
            run(*args, str(context), timeout=1200)
        else:
            image = service.get("image", "")
            if not isinstance(image, str) or not re.fullmatch(
                r"[a-zA-Z0-9][a-zA-Z0-9_./:@-]{0,200}", image
            ):
                raise ValueError("Invalid image reference")
            if run("docker", "image", "inspect", image, check=False)[1]:
                run("docker", "pull", image, timeout=900)
            run("docker", "tag", image, tag)
        frozen[name] = {
            "tag": tag,
            "id": run("docker", "image", "inspect", "--format", "{{.Id}}", tag)[0],
        }
    result = {"frozen": frozen, "web": web, "port": port, "health": health}
    tmp = directory / "release.tmp"
    tmp.write_text(json.dumps(result))
    tmp.replace(lockfile)
    return result


def bytes_limit(value, ceiling):
    match = re.fullmatch(r"(\d+)([kmgt]?)(?:i?b)?", str(value).lower())
    if not match:
        raise ValueError("Invalid container size")
    size = int(match[1]) * 1024 ** ("kmgt".index(match[2]) + 1 if match[2] else 0)
    if size < 1:
        raise ValueError("Expected positive container size")
    return min(size, ceiling)


def render(project, rev, lane):
    root = mount_data(project, lane)
    release = BASE / project / "releases" / rev
    frozen = json.loads((release / "release.json").read_text())
    services, web, port, health, settings = parse_release(release / "src")
    for name, s in services.items():
        recorded = frozen["frozen"][name]
        if (
            run("docker", "image", "inspect", "--format", "{{.Id}}", recorded["tag"])[0]
            != recorded["id"]
        ):
            raise ValueError("Image differs from built revision")
        safe = {
            k: v
            for k, v in s.items()
            if k
            in (
                "command",
                "entrypoint",
                "environment",
                "working_dir",
                "user",
                "healthcheck",
                "depends_on",
                "init",
                "read_only",
                "tmpfs",
            )
        }
        safe.update(
            image=recorded["tag"],
            security_opt=["no-new-privileges:true"],
            pids_limit=128,
            mem_limit="320m",
            cpus=1,
            restart=s.get("restart", "unless-stopped"),
            logging={
                "driver": "json-file",
                "options": {"max-size": "1m", "max-file": "2"},
            },
        )
        safe["mem_limit"] = bytes_limit(s.get("mem_limit", "320m"), 320 * 1024**2)
        cpu = Decimal(str(s.get("cpus", 1)))
        if not cpu.is_finite() or cpu <= 0:
            raise ValueError("Invalid CPU limit")
        safe["cpus"] = float(min(cpu, 1))
        if "shm_size" in s:
            safe["shm_size"] = bytes_limit(s["shm_size"], 64 * 1024**2)
        mounts = []
        for volume in s.get("volumes", []):
            origin, target, ro = volume_spec(name, volume)
            src = release / "src" / origin
            if origin.startswith("./") and ro and src.exists():
                source = src
            else:
                key = origin.removeprefix("./")
                if not NAME.fullmatch(key):
                    raise ValueError("Use a named volume or ./subfolder")
                source = root / key
                if not source.exists():
                    source.mkdir()
                    source.chmod(0o777)
            mounts.append(
                {
                    "type": "bind",
                    "source": str(source),
                    "target": target,
                    "read_only": ro,
                }
            )
        safe["volumes"] = mounts
        networks = s.get("networks") or ["default"]
        if not isinstance(networks, (dict, list)) or any(
            not NAME.fullmatch(n) for n in networks
        ):
            raise ValueError("Invalid project network")
        if isinstance(networks, dict) and any(
            opts and set(opts) - {"aliases"} for opts in networks.values()
        ):
            raise ValueError("Only network aliases supported")
        safe["networks"] = networks
        services[name] = safe
    spec = {
        "services": services,
        "networks": {
            n: {"internal": True}
            for service in services.values()
            for n in service["networks"]
        },
    }
    path = release / (lane + ".json")
    path.write_text(json.dumps(spec))
    return path, frozen


def readptr(folder):
    f = folder / "current"
    return f.read_text().strip() if f.exists() else ""


def endpoint(config, group, meta):
    cid = compose(config, group, "ps", "-q", meta["web"])[0]
    sandbox, raw_networks = run(
        "docker",
        "inspect",
        "--format",
        "{{.NetworkSettings.SandboxKey}} {{json .NetworkSettings.Networks}}",
        cid,
    )[0].split(" ", 1)
    if not re.fullmatch(r"/var/run/docker/netns/[a-f0-9]+", sandbox):
        raise ValueError("Invalid container network namespace")
    networks = json.loads(raw_networks)
    addr = ipaddress.IPv4Address(next(iter(networks.values()))["IPAddress"])
    if not addr.is_private:
        raise ValueError("Expected an internal guest endpoint")
    return {"host": str(addr), "port": meta["port"], "sandbox": sandbox}


def publish(folder, revision, address):
    shared = SHARE / folder.parent.name / folder.name
    path = shared / "endpoint.json"
    if address is None:
        path.unlink(missing_ok=True)
        return
    tmp = shared / "endpoint.new"
    tmp.write_text(json.dumps(dict(address, revision=revision)))
    tmp.replace(path)


def probe(port, path, timeout=8, read_body=True):
    if (
        not isinstance(path, str)
        or not path.startswith("/")
        or path.startswith("//")
        or len(path) > 2048
    ):
        raise ValueError("Invalid app path")
    conn = http.client.HTTPConnection(port["host"], port["port"], timeout=timeout)
    try:
        conn.request("GET", path)
        res = conn.getresponse()
        return {
            "status": res.status,
            "body": res.read(4096).decode(errors="replace") if read_body else "",
        }
    finally:
        conn.close()


def launch(config, group, meta, *, resume=False):
    compose(
        config,
        group,
        "up",
        "-d",
        "--no-build",
        "--pull",
        "never",
        "--no-recreate" if resume else "--remove-orphans",
        "--wait",
        "--wait-timeout",
        "90",
        timeout=120,
    )
    port = endpoint(config, group, meta)
    deadline = time.monotonic() + 45
    while (remaining := deadline - time.monotonic()) > 0:
        try:
            if (
                200
                <= probe(
                    port, meta["health"], timeout=min(remaining, 4), read_body=False
                )["status"]
                < 400
            ):
                return port
        except OSError:
            pass
        time.sleep(1)
    raise ValueError("HTTP readiness failed")


def record_update(marker, old, revision, phase):
    temp = marker.with_suffix(".next")
    temp.write_text(json.dumps({"old": old, "new": revision, "phase": phase}))
    temp.replace(marker)


def restart_previous(folder, group, old):
    if old:
        src = BASE / folder.parent.name / "releases" / old
        publish(
            folder,
            old,
            launch(
                src / (folder.name + ".json"),
                group,
                json.loads((src / "release.json").read_text()),
            ),
        )
        (folder / "current").write_text(old)
    else:
        (folder / "current").unlink(missing_ok=True)
        publish(folder, "", None)


def recover(folder, group, project, lane, old, rev):
    config = BASE / project / "releases" / rev / (lane + ".json")
    publish(folder, "", None)
    compose(config, group, "down", "--timeout", "5")
    root = mount_data(project, lane)
    backup = folder / "before.tar"
    run("tar", "-tf", str(backup))
    for item in root.iterdir():
        if item.is_dir() and not item.is_symlink():
            shutil.rmtree(item)
        else:
            item.unlink()
    run("tar", "-xpf", str(backup), "-C", str(root))
    restart_previous(folder, group, old)
    (folder / "updating").unlink(missing_ok=True)
    (folder / "previous").unlink(missing_ok=True)
    backup.unlink()


def execute(p):
    project, rev, op, lane = (p[k] for k in ("project", "rev", "op", "lane"))
    if (
        not ID.fullmatch(project)
        or not ID.fullmatch(rev)
        or lane not in ("dev", "live")
    ):
        raise ValueError("Invalid identity")
    if op == "diagnose":
        return diagnose(p["files"])
    folder = directory(project, lane)
    folder.mkdir(parents=True, exist_ok=True)
    group = "s-" + project + "-" + lane
    with (BASE / project / "lock").open("a") as lock:
        fcntl.flock(lock, fcntl.LOCK_EX)
        old = readptr(folder)
        active = BASE / project / "releases" / old / (lane + ".json")
        marker = folder / "updating"
        if marker.exists():
            interrupted = json.loads(marker.read_text())
            if interrupted.get("phase") == "snapshot":
                restart_previous(folder, group, interrupted["old"])
                marker.unlink()
            else:
                recover(
                    folder, group, project, lane, interrupted["old"], interrupted["new"]
                )
            old = readptr(folder)
            active = BASE / project / "releases" / old / (lane + ".json")
        if op == "revert":
            if old != rev:
                raise ValueError("Revision changed")
            previous = (folder / "previous").read_text()
            record_update(marker, previous, rev, "apply")
            recover(folder, group, project, lane, previous, rev)
            return {"revision": readptr(folder) or None}
        if op == "prepare":
            return prepare(project, rev, p["files"])
        if op == "status":
            services = []
            if old:
                output = compose(active, group, "ps", "--all", "--format", "json")[0]
                for line in output.splitlines():
                    row = json.loads(line)
                    services.append(
                        {
                            k: row.get(k)
                            for k in ("Service", "State", "Health", "ExitCode")
                        }
                    )
            running = any(s["State"] == "running" for s in services)
            failed = any(
                s["Health"] == "unhealthy"
                or s["State"] == "restarting"
                or (s["State"] == "exited" and s["ExitCode"])
                for s in services
            )
            state = (
                "stopped"
                if not old
                else "running"
                if running and not failed
                else "unavailable"
            )
            return {"revision": old or None, "state": state, "services": services}
        if op == "stop":
            if old and old != rev:
                raise ValueError("Revision changed")
            if old:
                publish(folder, "", None)
                compose(active, group, "down", "--timeout", "10")
                (folder / "current").unlink()
            publish(folder, "", None)
            return {"state": "stopped"}
        if op in ("logs", "probe", "port", "test"):
            if not old or (op != "logs" and old != rev):
                raise ValueError("Run check on this revision first")
            config, meta = render(project, old, lane)
            if op == "logs":
                return {
                    "logs": compose(
                        config, group, "logs", "--tail", "50", "--no-color"
                    )[0][-6500:]
                }
            if op == "test":
                settings = parse_release(config.parent / "src")[-1]
                test = settings.get("test")
                if (
                    not isinstance(test, list)
                    or not test
                    or not all(isinstance(s, str) for s in test)
                ):
                    raise ValueError("Set studio.json test to a command argument array")
                logs, rc = compose(
                    config,
                    group,
                    "exec",
                    "-T",
                    meta["web"],
                    *test,
                    timeout=90,
                    check=False,
                )
                return {"passed": not rc, "exit": rc, "logs": logs[-6500:]}
            port = endpoint(config, group, meta)
            return {"port": port} if op == "port" else probe(port, p.get("path", "/"))
        if op != "activate":
            raise ValueError("Unknown operation")
        config, meta = render(project, rev, lane)
        if old == rev:
            try:
                port = endpoint(config, group, meta)
                if 200 <= probe(port, meta["health"], read_body=False)["status"] < 400:
                    publish(folder, rev, port)
                    return dict(port, state="ready", revision=rev)
            except (OSError, ValueError):
                pass
            # A cold start can outlast the first HTTP probe. Reuse this
            # revision and its volumes without replacing the rollback snapshot.
            port = launch(config, group, meta, resume=True)
            publish(folder, rev, port)
            return dict(port, state="ready", revision=rev)
        root = volume_root(project, lane)
        backup = folder / "before.tar"
        record_update(marker, old, rev, "snapshot")
        try:
            if old:
                publish(folder, "", None)
                compose(active, group, "down", "--timeout", "10")
            run("tar", "--sparse", "-cpf", str(backup) + ".next", "-C", str(root), ".")
            Path(str(backup) + ".next").replace(backup)
            record_update(marker, old, rev, "apply")
        except Exception:
            restart_previous(folder, group, old)
            marker.unlink()
            raise
        try:
            port = launch(config, group, meta)
            tmp = folder / "next"
            tmp.write_text(rev)
            tmp.replace(folder / "current")
            publish(folder, rev, port)
        except Exception as exc:
            logs = compose(config, group, "logs", "--tail", "20", check=False)[0][
                -2500:
            ]
            recover(folder, group, project, lane, old, rev)
            raise ValueError(str(exc) + "\n" + logs) from exc
        (folder / "previous").write_text(old)
        marker.unlink()
        return dict(port, state="ready", revision=rev)


if __name__ == "__main__":
    try:
        if sys.argv[1:] == ["mounts"]:
            restore_mounts()
        elif sys.argv[1:] == ["resume"]:
            for pointer in BASE.glob("*/*/current"):
                lane, project = pointer.parent.name, pointer.parent.parent.name
                if lane in ("dev", "live") and ID.fullmatch(project):
                    try:
                        execute(
                            dict(
                                project=project,
                                rev=readptr(pointer.parent),
                                lane=lane,
                                op="activate",
                            )
                        )
                    except Exception as exc:
                        print(
                            "Resume failed",
                            project,
                            lane,
                            str(exc)[:200],
                            file=sys.stderr,
                        )
        else:
            print(json.dumps(execute(json.load(sys.stdin))))
    except Exception as exc:
        print(json.dumps({"error": str(exc)[-5000:]}))
        sys.exit(1)
