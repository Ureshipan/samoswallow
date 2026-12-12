#!/bin/sh
export PATH=/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin
mount -o remount,rw /
mount -t proc proc /proc 2>/dev/null || true
mount -t sysfs sysfs /sys 2>/dev/null || true
mount -t devtmpfs devtmpfs /dev 2>/dev/null || true
mkdir -p /dev/pts /dev/shm /run /sys/fs/cgroup /var/log
mount -t devpts devpts /dev/pts 2>/dev/null || true
mount -t tmpfs tmpfs /run
mount -t tmpfs tmpfs /dev/shm
mount -t cgroup2 none /sys/fs/cgroup
hostname studio-guest
for module in loop virtio_net overlay bridge br_netfilter veth nf_nat ip_tables iptable_nat xt_MASQUERADE nf_conntrack nf_tables; do modprobe "$module" || true; done
ip link set lo up
for dev in /sys/class/net/*; do
    nic=${dev##*/}
    if [ "$nic" != lo ]; then ip link set "$nic" up; ip address add 10.0.2.15/24 dev "$nic"; ip route add default via 10.0.2.2; break; fi
done
mkdir -p /root/.ssh
/usr/sbin/sshd -o PasswordAuthentication=no -o PermitRootLogin=prohibit-password -o KbdInteractiveAuthentication=no -o X11Forwarding=no
if [ -f /usr/local/bin/studio-workload ]; then
    python3 /usr/local/bin/studio-workload mounts || exec /sbin/init
fi
export HTTP_PROXY=http://10.0.2.100:3128 HTTPS_PROXY=http://10.0.2.100:3128 NO_PROXY=localhost,127.0.0.1
dockerd --exec-opt native.cgroupdriver=cgroupfs --storage-driver=overlay2 --log-opt max-size=1m --log-opt max-file=1 > /var/log/docker.log 2>&1 &
if [ -f /usr/local/bin/studio-workload ]; then
    (
        until docker info >/dev/null 2>&1; do sleep 2; done
        python3 /usr/local/bin/studio-workload resume
    ) >>/var/log/studio-resume.log 2>&1 &
fi
exec /sbin/init
