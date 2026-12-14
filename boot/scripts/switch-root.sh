#!/bin/sh
# PID 1 in the target initramfs only. Keep the overlay backing mounts
# reachable through /run after BusyBox frees the original initramfs.
set -eu
for mod in loop squashfs overlay; do
    [ -d "/sys/module/$mod" ] || insmod "/lib/modules/$(uname -r)/$mod.ko"
done
mkdir /run/lower
losetup -r /dev/loop0 /target.squashfs
mount -t squashfs -o ro /dev/loop0 /run/lower
/scripts/overlayfs-setup.sh --lower /run/lower --upper /run/upper --work /run/work --merged /newroot
if [ -s /etc/resolv.conf ]; then
    cp /etc/resolv.conf /newroot/etc/resolv.conf
fi
# PID 1 recorded what it verified in /run/phase-boot-proof.json; moving /run
# below carries it into Debian for the console. Hand over only a root-owned,
# world-readable regular file. Anything else is dropped, so the console shows
# an unverified boot rather than trusting a link or a special file.
proof=/run/phase-boot-proof.json
if [ -L "$proof" ] || { [ -e "$proof" ] && [ ! -f "$proof" ]; }; then
    rm -rf "$proof"
elif [ -f "$proof" ]; then
    chown 0:0 "$proof" && chmod 0644 "$proof" || rm -f "$proof"
fi
mount -o remount,rw /proc
umount /tmp
for dir in proc sys dev run; do
    mount -o move "/$dir" "/newroot/$dir"
done
echo "PHASE_BOOT: switch_root to systemd"
exec switch_root /newroot /sbin/init
