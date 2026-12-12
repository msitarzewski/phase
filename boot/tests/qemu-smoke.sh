#!/bin/sh
# Boot the actual init in Private mode, with no NIC and only disposable media.
# Set EFI_LOADER and UEFI_CODE (optionally UEFI_VARS) to exercise the FAT32 VM disk.
# Usage: qemu-smoke.sh x86_64|arm64 KERNEL STATIC_BUSYBOX [virtio_blk.ko.xz]
set -eu
[ "$#" -ge 3 ] && [ "$#" -le 4 ] || { echo "Usage: $0 ARCH KERNEL BUSYBOX [virtio_blk.ko.xz]" >&2; exit 2; }
case "$1" in
    x86_64) qemu="qemu-system-x86_64"; machine=q35; serial=ttyS0 ;;
    arm64) qemu="qemu-system-aarch64"; machine=virt; serial=ttyAMA0 ;;
    *) echo "Unsupported architecture: $1" >&2; exit 2 ;;
esac
for input in "$2" "$3" "${4:-$3}"; do
    [ -f "$input" ] && [ -s "$input" ] || { echo "Expected regular file: $input" >&2; exit 2; }
done
boot=$(CDPATH='' cd "$(dirname "$0")/.." && pwd)
out=$(mktemp -d "${TMPDIR:-/tmp}/phase-qemu.XXXXXXXX")
echo "Retained VM and transcript in $out"
cp -R "$boot/initramfs" "$out/source"
# Debian cloud kernels build the block driver as a module. Load it before
# /init so even early disk writes are observable. No mounts or test hooks in /init.
rdinit=/init
if [ "$#" -eq 4 ]; then
    xz -dc "$4" > "$out/source/virtio_blk.ko"
    rdinit=/smoke-init
    printf '%s\n' '#!/bin/sh' '/bin/insmod /virtio_blk.ko || exit 1' 'exec /init' > "$out/source$rdinit"
    chmod +x "$out/source$rdinit"
fi
for image in seed repeat; do
    BUSYBOX="$3" "$boot/scripts/build-initramfs.sh" --source "$out/source" --arch "$1" \
        --output "$out/$image.img" > "$out/$image.log"
done
cmp "$out/seed.img" "$out/repeat.img"
if [ -n "${EFI_LOADER:-}${UEFI_CODE:-}" ]; then
    : "${EFI_LOADER:?Missing systemd-boot EFI}" "${UEFI_CODE:?Missing EDK2 firmware}"
    [ -f "$EFI_LOADER" ] && [ -f "$UEFI_CODE" ] || exit 2
    loader=$(cd "$(dirname "$EFI_LOADER")" && pwd)/$(basename "$EFI_LOADER")
    for build in first second; do
        mkdir -p "$out/$build/kernel"
        cp "$2" "$out/$build/kernel/vmlinuz-$1"
        make -C "$boot" vm ARCH="$1" BUILD_DIR="$out/$build" VM_INITRAMFS="$out/seed.img" \
            VM_RDINIT="$rdinit" SYSTEMD_BOOT_X86="$loader" SYSTEMD_BOOT_ARM="$loader" > "$out/$build.log"
    done
    cmp "$out/first/phase-boot-$1-vm.img" "$out/second/phase-boot-$1-vm.img"
    cp "$out/first/phase-boot-$1-vm.img" "$out/scratch.img"
else
    mformat -i "$out/scratch.img" -C -T 32768 -N 50484153 -v PHASE_ESP ::
fi
python3 - "$out" "$qemu" "$machine" "$serial" "$rdinit" "$2" <<'PYTHON'
import hashlib
import os
from pathlib import Path
import selectors
import shutil
import subprocess
import sys
import time

out, qemu, machine, serial, rdinit, kernel = sys.argv[1:]
out = Path(out)
disk = out / "scratch.img"
def sha(path):
    return hashlib.sha256(path.read_bytes()).hexdigest()

before = sha(disk)
print("kernel", sha(Path(kernel)), "initramfs", sha(out / "seed.img"), flush=True)
args = [qemu, "-machine", machine, "-accel", "tcg", "-cpu", "max", "-m", "512",
        "-nic", "none", "-no-reboot", "-display", "none", "-monitor", "none", "-serial", "stdio",
        "-drive", "file=scratch.img,format=raw,if=virtio"]
if os.environ.get("UEFI_CODE"):
    firmware = Path(os.environ["UEFI_CODE"]).resolve()
    if os.environ.get("UEFI_VARS"):
        shutil.copyfile(os.environ["UEFI_VARS"], out / "vars.fd")
        args += ["-drive", f"if=pflash,format=raw,readonly=on,file={firmware}",
                 "-drive", "if=pflash,format=raw,file=vars.fd"]
    else:
        args += ["-bios", str(firmware)]
else:
    args += ["-kernel", str(Path(kernel).resolve()), "-initrd", "seed.img", "-append",
             f"rdinit={rdinit} console={serial},115200 quiet loglevel=0 phase.mode=private phase.nowrite=true"]
deadline = time.monotonic() + 90
data = bytearray()
sent = False
with (out / "serial.log").open("wb") as log, (out / "qemu.log").open("wb") as errors:
    vm = subprocess.Popen(args, cwd=out, stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=errors)
    try:
        with selectors.DefaultSelector() as selector:
            selector.register(vm.stdout, selectors.EVENT_READ)
            while True:
                remaining = deadline - time.monotonic()
                if remaining <= 0 or not selector.select(remaining):
                    raise SystemExit("QEMU serial timeout")
                chunk = os.read(vm.stdout.fileno(), 65536)
                if not chunk:
                    break
                log.write(chunk)
                sys.stdout.buffer.write(chunk)
                sys.stdout.buffer.flush()
                data.extend(chunk)
                if not sent and b"PHASE_BOOT: recovery ready" in data:
                    # The echo of the command itself must never satisfy the assertion.
                    vm.stdin.write(b"uname -r; cat /proc/mounts; test -b /dev/vda && echo MEDIA-OK; poweroff -f\n")
                    vm.stdin.flush()
                    sent = True
        if vm.wait(timeout=5) != 0:
            raise SystemExit("QEMU failed, see qemu.log")
    finally:
        if vm.poll() is None:
            vm.kill()
            vm.wait()
lines = data.replace(b"\r", b"").splitlines()
for expected in [b"PHASE_BOOT: mode=private nowrite=true cache=false",
                 b"PHASE_BOOT: private offline", b"PHASE_BOOT: recovery ready", b"MEDIA-OK"]:
    if expected not in lines:
        raise SystemExit(f"Missing guest evidence: {expected!r}")
if any(line.startswith(b"/dev/") or b" /boot " in line for line in lines):
    raise SystemExit("Guest mounted block storage")
after = sha(disk)
print("disk before", before, "after", after)
if before != after:
    raise SystemExit("Guest changed the disposable disk")
print("PASS", machine, "offline Private seed boot and poweroff")
PYTHON
