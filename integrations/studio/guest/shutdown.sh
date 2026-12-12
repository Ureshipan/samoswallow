#!/bin/sh
# Flush and unmount the guest disks before systemd terminates the emulator.
set -eu
here=$(dirname "$0")
"$here/connect.sh" 'sync && /sbin/poweroff' || true
for delay in $(seq 1 32); do
    kill -0 "$MAINPID" 2>/dev/null || exit 0
    sleep 1
done
