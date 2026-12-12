#!/bin/bash
# Provision an independent, finite guest disk. Never overwrite an existing filesystem.
set -euo pipefail
umask 077
here=$(cd "$(dirname "$0")" && pwd)
root=${STUDIO_ROOT:-"$HOME/.local/share/samos-studio"}
dir="$root/guest"
mkdir -p "$dir"
if [[ -e "$dir/disk.raw" ]]; then echo "Guest disk already exists" >&2; exit 1; fi
if [[ ! -e "$dir/key" ]]; then ssh-keygen -q -t ed25519 -N '' -f "$dir/key"; fi
work=$(mktemp -d "$dir/setup.XXXXXX")
bootstrap=${STUDIO_BOOTSTRAP_CONTAINER:-studio-bootstrap-$(date +%s)}
cleanup(){
    if [[ -z "${STUDIO_BOOTSTRAP_CONTAINER:-}" ]]; then docker rm "$bootstrap" >/dev/null 2>&1 || true; fi
    rm -rf -- "$work"
}
trap cleanup EXIT
if [[ -z "${STUDIO_BOOTSTRAP_CONTAINER:-}" ]]; then
    docker run --name "$bootstrap" alpine:3.22 sh -ec 'apk add --no-cache docker docker-cli-compose openssh iproute2 ca-certificates iptables python3 py3-yaml tar e2fsprogs curl && ssh-keygen -A'
fi
docker export "$bootstrap" -o "$work/base.tar"
mkdir -p "$work/tree/root/.ssh" "$work/tree/etc" "$work/tree/lib/modules"
cp "$dir/key.pub" "$work/tree/root/.ssh/authorized_keys"
chmod 600 "$work/tree/root/.ssh/authorized_keys"
cp "$here/init.sh" "$work/tree/studio-init"
chmod 755 "$work/tree/studio-init"
# BusyBox init handles child reaping and graceful poweroff after our early setup.
printf '%s\n' '::shutdown:/sbin/swapoff -a' '::shutdown:/bin/umount -a -r' > "$work/tree/etc/inittab"
kernel=$(uname -r)
cp -a "/lib/modules/$kernel" "$work/tree/lib/modules/"
docker cp "$bootstrap:/etc/ssh/ssh_host_ed25519_key.pub" "$work/host.pub"
awk '{print "[127.0.0.1]:18695",$1,$2}' "$work/host.pub" > "$dir/known_hosts"
# Append platform files as UID 0 to a trusted distribution filesystem archive.
tar --owner=0 --group=0 -rf "$work/base.tar" -C "$work/tree" root/.ssh studio-init etc/inittab lib/modules
truncate -s 14G "$work/disk.raw"
/usr/sbin/mkfs.ext4 -q -F -L SAMOSSTUDIO -d "$work/base.tar" "$work/disk.raw"
cp "/boot/vmlinuz-$kernel" "$dir/kernel"
cp "/boot/initrd.img-$kernel" "$dir/initrd"
mv "$work/disk.raw" "$dir/disk.raw"
