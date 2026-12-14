#!/bin/sh
# Flush and unmount the guest disks before systemd terminates the emulator.
set -eu
here=$(dirname "$0")
"$here/connect.sh" 'sh -s' <<'GUEST' || true
# Let Docker stop writers before unmounting their filesystems.
touch /run/studio-stopping
pid=$(cat /run/docker.pid 2>/dev/null || true)
if [ -n "$pid" ] && [ "$(cat "/proc/$pid/comm" 2>/dev/null)" = dockerd ]; then
    kill -TERM "$pid"
    for delay in $(seq 1 17); do
        kill -0 "$pid" 2>/dev/null || break
        sleep 1
    done
fi
sync
for target in /var/lib/studio/*/*/data; do
    mountpoint -q "$target" && umount "$target"
done
sync
/sbin/poweroff
GUEST
for delay in $(seq 1 18); do
    kill -0 "$MAINPID" 2>/dev/null || exit 0
    sleep 1
done
