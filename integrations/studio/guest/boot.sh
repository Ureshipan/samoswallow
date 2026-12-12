#!/bin/sh
set -eu
dir="${STUDIO_ROOT:-$HOME/.local/share/samos-studio}/guest"
exec /usr/bin/qemu-system-x86_64 -name samos-compose -machine q35,accel=kvm:tcg -cpu max -smp 2 -m 1792 -nodefaults -display none -monitor none -serial stdio -no-reboot \
 -kernel "$dir/kernel" -initrd "$dir/initrd" -append 'root=LABEL=SAMOSSTUDIO noresume rw init=/studio-init console=ttyS0 net.ifnames=0 panic=1 quiet' \
 -drive "file=$dir/disk.raw,format=raw,if=virtio,cache=writeback" \
 -virtfs "local,path=${STUDIO_ROOT:-$HOME/.local/share/samos-studio}/persistent,mount_tag=studiofiles,security_model=mapped-xattr,id=files" \
 -netdev 'user,id=net,restrict=on,hostfwd=tcp:127.0.0.1:18695-:22,guestfwd=tcp:10.0.2.100:3128-cmd:/usr/bin/socat - TCP:127.0.0.1:18696' -device virtio-net-pci,netdev=net
