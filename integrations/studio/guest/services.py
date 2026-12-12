"""Install/refresh isolated studio services after provisioning the VM once."""

from pathlib import Path
import os
import shutil
import subprocess
import time

os.umask(0o077)
home = Path.home()
root = home / ".local/share/samos-studio"
runtime = home / ".local/share/samos-runtime/studio"
source = Path(__file__).resolve().parent
(root / "persistent").mkdir(mode=0o700, exist_ok=True)
(root / "native/sources").mkdir(mode=0o700, parents=True, exist_ok=True)
(root / "native/apps").mkdir(mode=0o700, parents=True, exist_ok=True)
shutil.copy2(source.parent / "compose_engine.py", runtime / "compose_engine.py")
(runtime / "guest").mkdir(mode=0o700, exist_ok=True)
for path in source.glob("*"):
    if path.is_file() and path.suffix in (".sh", ".py"):
        shutil.copy2(path, runtime / "guest" / path.name)
units = home / ".config/systemd/user"
for name, cmd in {
    "egress": f"/usr/bin/python3 -IB {runtime}/guest/egress.py",
    "vm": f"/bin/sh {runtime}/guest/boot.sh",
    "native": f"/usr/bin/python3 -IB {runtime}/compose_engine.py",
    "source": f"/usr/bin/git daemon --listen=127.0.0.1 --port=18697 --base-path={root}/native/sources --forbid-override=receive-pack --forbid-override=upload-archive {root}/native/sources",
}.items():
    bounds = {
        "vm": f"BindPaths={root}/guest {root}/persistent",
        "egress": "",
        "native": f"BindReadOnlyPaths={root}/native/apps {root}/native/allowed\nBindPaths={root}/guest {root}/persistent",
        "source": f"BindReadOnlyPaths={root}/native/sources",
    }[name]
    (root / "native/allowed").mkdir(exist_ok=True)
    shutdown = (
        f"ExecStop=/bin/sh {runtime}/guest/shutdown.sh\nTimeoutStopSec=45"
        if name == "vm"
        else ""
    )
    (units / f"samos-studio-{name}.service").write_text(f"""[Unit]
Description=Samos isolated Compose {name}
[Service]
ExecStart={cmd}
{shutdown}
Environment=STUDIO_ROOT={root}
ProtectSystem=strict
ProtectHome=tmpfs
BindReadOnlyPaths={runtime}
{bounds}
InaccessiblePaths=-/run/docker.sock -/etc/samoswallow -/run/libvirt
PrivateTmp=yes
NoNewPrivileges=yes
UMask=0077
Restart=on-failure
RestartSec=5
[Install]
WantedBy=default.target
""")
subprocess.run(["systemctl", "--user", "daemon-reload"], check=True)
subprocess.run(
    [
        "systemctl",
        "--user",
        "enable",
        "--now",
        "samos-studio-egress",
        "samos-studio-vm",
        "samos-studio-source",
        "samos-studio-native",
    ],
    check=True,
)

for _ in range(120):
    if (
        subprocess.run(
            [runtime / "guest/connect.sh", "true"], capture_output=True
        ).returncode
        == 0
    ):
        break
    time.sleep(2)
else:
    raise SystemExit("Guest SSH unavailable")
for src, dest in [
    ("workload.py", "/usr/local/bin/studio-workload"),
    ("init.sh", "/studio-init"),
]:
    with (source / src).open("rb") as f:
        subprocess.run(
            [
                runtime / "guest/connect.sh",
                f"cat >{dest}.next && chmod 755 {dest}.next && mv {dest}.next {dest}",
            ],
            stdin=f,
            check=True,
        )
subprocess.run(
    [runtime / "guest/connect.sh", "python3 /usr/local/bin/studio-workload mounts"],
    check=True,
)
