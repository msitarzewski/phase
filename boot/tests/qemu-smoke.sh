#!/bin/sh
# Boot the actual init in Private mode, with no NIC and only disposable media.
# Set EFI_LOADER and UEFI_CODE (optionally UEFI_VARS) to exercise the FAT32 VM disk.
# Usage: qemu-smoke.sh x86_64|arm64 KERNEL STATIC_BUSYBOX [virtio_blk.ko.xz]
# Live demos: qemu-smoke.sh demo1|demo2|demo3|demo3-uefi|check-rtc x86_64|arm64 LAB_DIR
set -eu
[ "$#" -ge 3 ] && [ "$#" -le 4 ] || {
    echo "Usage: $0 ARCH KERNEL BUSYBOX [virtio_blk.ko.xz] or $0 demo1|demo2|demo3|demo3-uefi|check-rtc ARCH LAB_DIR" >&2
    exit 2
}
demo=private
case "$1" in
    demo1|demo2|demo3|demo3-uefi|check-rtc)
        demo=$1
        lab=$(cd "$3" && pwd)
        provider=$lab/provider/stable/$2
        if [ "$demo" = demo1 ]; then
            set -- "$2" "$provider/kernel" "$provider/initramfs"
        else
            set -- "$2" "$lab/kernel/vmlinuz-$2" "$lab/seed.img"
        fi
        if [ "$demo" != demo3-uefi ]; then
            unset UEFI_CODE UEFI_VARS EFI_LOADER
        fi
        ;;
esac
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
rdinit=/init
if [ "$demo" != private ]; then
    cp "$3" "$out/seed.img"
    if [ "$demo" != demo1 ]; then
        if [ "$demo" = demo3 ] || [ "$demo" = demo3-uefi ]; then
            HOME="$out" "${PLASMD:-plasmd}" serve --bind 127.0.0.1 --port "${LAB_PORT:-18080}" \
                --artifacts "$lab/provider" --arch "$1" \
                --manifest-url "http://10.0.2.2:${LAB_PORT:-18080}/stable/$1/boot.json" \
                --dht-listen /ip4/127.0.0.1/tcp/0 --dht-addr-file "$out/dht.addrs" \
                --no-mdns >/dev/null 2>&1 &
        else
            HOME="$out" "${PLASMD:-plasmd}" serve --bind 127.0.0.1 --port "${LAB_PORT:-18080}" \
                --artifacts "$lab/provider" --arch "$1" --no-dht --no-mdns >/dev/null 2>&1 &
        fi
        provider_pid=$!
        trap 'kill "$provider_pid" 2>/dev/null || true; wait "$provider_pid" 2>/dev/null || true' EXIT
    fi
else
    cp -R "$boot/initramfs" "$out/source"
    # Debian cloud kernels build the block driver as a module. Load it before
    # /init so even early disk writes are observable. No mounts or test hooks in /init.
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
fi
if [ "$demo" = demo3-uefi ]; then
    if [ -z "${UEFI_CODE:-}" ]; then
        if [ "$1" = x86_64 ]; then
            for fw in /opt/homebrew/share/qemu/edk2-x86_64-code.fd /usr/local/share/qemu/edk2-x86_64-code.fd /usr/share/OVMF/OVMF_CODE.fd /usr/share/edk2/ovmf/OVMF_CODE.fd; do
                [ -f "$fw" ] && { UEFI_CODE=$fw; break; }
            done
            if [ -z "${UEFI_VARS:-}" ]; then
                for fv in /opt/homebrew/share/qemu/edk2-i386-vars.fd /usr/local/share/qemu/edk2-i386-vars.fd /usr/share/OVMF/OVMF_VARS.fd; do
                    [ -f "$fv" ] && { UEFI_VARS=$fv; break; }
                done
            fi
        else
            for fw in /opt/homebrew/share/qemu/edk2-aarch64-code.fd /usr/local/share/qemu/edk2-aarch64-code.fd /usr/share/AAVMF/AAVMF_CODE.fd /usr/share/qemu-efi-aarch64/QEMU_EFI.fd; do
                [ -f "$fw" ] && { UEFI_CODE=$fw; break; }
            done
            if [ -z "${UEFI_VARS:-}" ]; then
                for fv in /opt/homebrew/share/qemu/edk2-arm-vars.fd /usr/local/share/qemu/edk2-arm-vars.fd /usr/share/AAVMF/AAVMF_VARS.fd; do
                    [ -f "$fv" ] && { UEFI_VARS=$fv; break; }
                done
            fi
        fi
    fi
    : "${UEFI_CODE:?Missing EDK2 UEFI firmware for demo3-uefi}"
    export UEFI_CODE UEFI_VARS
    EFI_LOADER=${EFI_LOADER:-$lab/kernel/loader.efi}
    [ -f "$EFI_LOADER" ] || { echo "Missing systemd-boot EFI loader: $EFI_LOADER" >&2; exit 2; }
    export EFI_LOADER
elif [ -n "${EFI_LOADER:-}${UEFI_CODE:-}" ]; then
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
python3 - "$out" "$qemu" "$machine" "$serial" "$rdinit" "$2" "$demo" "$1" "${lab:-}" "${provider_pid:-}" <<'PYTHON'
import hashlib
import json
import re
import os
from pathlib import Path
import selectors
import shutil
import subprocess
import sys
import tempfile
import time
import urllib.request

out, qemu, machine, serial, rdinit, kernel, demo, arch, lab, provider_pid = sys.argv[1:]
out = Path(out)
disk = out / "scratch.img"
def sha(path):
    return hashlib.sha256(path.read_bytes()).hexdigest()

before = None
if demo != "demo3-uefi":
    before = sha(disk)
    print("kernel", sha(Path(kernel)), "initramfs", sha(out / "seed.img"), flush=True)
live = demo != "private"
discover = demo in ("demo3", "demo3-uefi")
live_chat = os.environ.get("LIVE_CHAT") == "1"
# The synthetic max CPU can leave arm64 kexec_load returning EBUSY.
cpu = "cortex-a72" if live and arch == "arm64" else "max"
args = [qemu, "-machine", machine, "-accel", "tcg", "-cpu", cpu,
        "-no-reboot", "-display", "none", "-monitor", "none", "-serial", "stdio"]
if not live:
    args += ["-m", "512", "-nic", "none", "-drive", "file=scratch.img,format=raw,if=virtio"]
if not live and os.environ.get("UEFI_CODE"):
    firmware = Path(os.environ["UEFI_CODE"]).resolve()
    if os.environ.get("UEFI_VARS"):
        shutil.copyfile(os.environ["UEFI_VARS"], out / "vars.fd")
        args += ["-drive", f"if=pflash,format=raw,readonly=on,file={firmware}",
                 "-drive", "if=pflash,format=raw,file=vars.fd"]
    else:
        args += ["-bios", str(firmware)]
elif not live:
    args += ["-kernel", str(Path(kernel).resolve()), "-initrd", "seed.img", "-append",
             f"rdinit={rdinit} console={serial},115200 quiet loglevel=0 phase.mode=private phase.nowrite=true"]
else:
    port = int(os.environ.get("LAB_PORT", 18080))
    path = f"/stable/{arch}/boot.json"
    cmdline = (f"console={serial},115200 quiet systemd.show_status=no phase.mode=local "
               "phase.nowrite=true phase.demo=1 ro")
    if live_chat:
        cmdline += " phase.livechat=1"
    if demo != "demo1":
        origin = f"http://127.0.0.1:{port}"
        opener = urllib.request.build_opener(urllib.request.ProxyHandler({}))
        for _ in range(100):
            os.kill(int(provider_pid), 0)
            try:
                with opener.open(origin + path, timeout=2) as response:
                    manifest = response.read()
                break
            except OSError:
                time.sleep(.1)
        else:
            raise SystemExit("Local provider unavailable")
        if manifest != (Path(lab) / "provider" / path[1:]).read_bytes():
            raise SystemExit("Wrong signed provider envelope")
        for endpoint in ("/manifest.json", f"/stable/{arch}/manifest.json"):
            with opener.open(origin + endpoint, timeout=5) as response:
                legacy = json.load(response)
            if legacy["manifest_version"] != 1 or "signed" in legacy or legacy["arch"] != arch:
                raise SystemExit("Unexpected Contract A response")
        print("PASS plasmd serve: both Contract A endpoints + separate Contract B", flush=True)
        if discover:
            addr_file = out / "dht.addrs"
            bootstrap = None
            for _ in range(150):
                os.kill(int(provider_pid), 0)
                if addr_file.exists():
                    for candidate in addr_file.read_text().splitlines():
                        candidate = candidate.strip()
                        if candidate.startswith("/ip4/127.0.0.1/tcp/") and "/p2p/" in candidate:
                            bootstrap = candidate.replace("/ip4/127.0.0.1/", "/ip4/10.0.2.2/", 1)
                            break
                if bootstrap:
                    break
                time.sleep(.1)
            else:
                raise SystemExit("Provider DHT multiaddr unavailable")
            cmdline += f" phase.bootstrap={bootstrap}"
        else:
            cmdline += f" phase.provider=http://10.0.2.2:{port}{path}"
    rtc = "2024-01-01T00:00:00" if demo == "check-rtc" else "utc"
    args += ["-m", "2048", "-smp", "2", "-nic", "user,model=virtio-net-pci",
             "-rtc", f"base={rtc},clock=host"]
    if demo == "demo3-uefi":
        efi_name = "BOOTAA64.EFI" if arch == "arm64" else "BOOTX64.EFI"
        (out / "loader.conf").write_text("default demo3.conf\ntimeout 0\n")
        (out / "demo3.conf").write_text(
            f"title Phase Boot Demo 3\nlinux /vmlinuz-{arch}\ninitrd /initramfs-{arch}.img\noptions {cmdline}\n"
        )
        subprocess.run(["mformat", "-i", str(disk), "-C", "-F", "-T", "262144", "-N", "50484153", "-v", "PHASE_ESP", "::"], check=True)
        subprocess.run(["mmd", "-i", str(disk), "::/EFI", "::/EFI/BOOT", "::/loader", "::/loader/entries"], check=True)
        subprocess.run(["mcopy", "-i", str(disk), os.environ["EFI_LOADER"], f"::/EFI/BOOT/{efi_name}"], check=True)
        subprocess.run(["mcopy", "-i", str(disk), str(out / "loader.conf"), "::/loader/"], check=True)
        subprocess.run(["mcopy", "-i", str(disk), str(out / "demo3.conf"), "::/loader/entries/"], check=True)
        subprocess.run(["mcopy", "-i", str(disk), str(Path(kernel).resolve()), f"::/vmlinuz-{arch}"], check=True)
        subprocess.run(["mcopy", "-i", str(disk), str(out / "seed.img"), f"::/initramfs-{arch}.img"], check=True)
        before = sha(disk)
        print("kernel", sha(Path(kernel)), "initramfs", sha(out / "seed.img"), "uefi_disk", before, flush=True)
        firmware = Path(os.environ["UEFI_CODE"]).resolve()
        if os.environ.get("UEFI_VARS"):
            shutil.copyfile(os.environ["UEFI_VARS"], out / "vars.fd")
            args += ["-drive", f"if=pflash,format=raw,readonly=on,file={firmware}",
                     "-drive", "if=pflash,format=raw,file=vars.fd"]
        else:
            args += ["-bios", str(firmware)]
        args += ["-drive", "file=scratch.img,format=raw,if=none,id=test",
                 "-device", "virtio-blk-pci,drive=test"]
    else:
        args += ["-kernel", str(Path(kernel).resolve()),
                 "-initrd", "seed.img", "-append", cmdline, "-drive", "file=scratch.img,format=raw,if=none,id=test",
                 "-device", "virtio-blk-pci,drive=test"]
deadline = time.monotonic() + (300 if live else 90)
pending = bytearray()

def serial_line(raw):
    line = re.sub(rb"\x1b\[[0-9;?]*[a-zA-Z]", b"", raw).replace(b"\r", b"")
    if live:
        # systemd may reset the console immediately before the first assertion,
        # without a newline. Retain the actual marker and drop that prefix.
        if b"PHASE_BOOT:" in line:
            line = line[line.index(b"PHASE_BOOT:"):]
        # Only retain diagnostic lines, never cmdlines, peer or journal dumps.
        if not line.startswith((b"PHASE_BOOT:", b"[NET-", b"[OVERLAY]", b"VERIFIED", b"FAILED",
                                b"  Error:", b"  Arch:", b"  Version:", b"  Channel:",
                                b"mount:", b"insmod:", b"losetup:", b"/scripts/", b"/init:",
                                b"switch_root:", b"curl:", b"jq:", b"systemd[1]:")):
            return
        line = re.sub(rb"(?<![0-9.])(?!127\.0\.0\.1)(?:[0-9]{1,3}\.){3}[0-9]{1,3}", b"[address]", line)
        line = re.sub(rb"(?:12D3|Qm|16Uiu)[A-Za-z0-9]{28,}", b"[peer]", line)
    log.write(line + b"\n")
    log.flush()
    print(line.decode(errors="replace"), flush=True)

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
                pending.extend(chunk)
                while b"\n" in pending:
                    line, _, pending = pending.partition(b"\n")
                    serial_line(line)
                data.extend(chunk)
                if b"Kernel panic" in data:
                    raise SystemExit("Guest kernel panic")
                if not sent and b"PHASE_BOOT: recovery ready" in data:
                    if demo == "check-rtc":
                        vm.stdin.write(b"poweroff -f\n")
                    elif not live:
                        # The command echo must never satisfy the assertion.
                        vm.stdin.write(b"uname -r; cat /proc/mounts; test -b /dev/vda && echo MEDIA-OK; poweroff -f\n")
                    else:
                        raise SystemExit("Guest failed to hand off")
                    vm.stdin.flush()
                    sent = True
        if vm.wait(timeout=5) != 0:
            raise SystemExit("QEMU failed, see qemu.log")
    finally:
        if vm.poll() is None:
            vm.kill()
            vm.wait()
lines = data.replace(b"\r", b"").splitlines()
after = sha(disk)
print("disk before", before, "after", after)
if before != after:
    raise SystemExit("Guest changed the disposable disk")
if live:
    serial_data = (out / "serial.log").read_text()
    if demo == "check-rtc":
        if not sent or "RTC clock skew" not in serial_data or any(
                m in serial_data for m in ["VERIFIED", "phase-fetch SHA-256", "kexec loaded", "target boot_id="]):
            raise SystemExit("Guest failed to reject pre-2025 RTC")
        print("PASS", arch, "invalid RTC rejected before handoff")
        sys.exit(0)
    ids = re.findall(r"^PHASE_BOOT: (seed|target) boot_id=([0-9a-f-]{36})$", serial_data, re.M)
    if [name for name, _ in ids] != (["seed", "target"] if demo in ("demo2", "demo3", "demo3-uefi") else ["target"]):
        raise SystemExit("Missing kernel boot IDs")
    if len(set(value for _, value in ids)) != len(ids):
        raise SystemExit("Kernel boot ID did not change")
    network = ["VirtIO drivers loaded", "writable test disk present", "DHCP up"]
    expected = []
    if demo in ("demo2", "demo3", "demo3-uefi"):
        expected = ["seed boot_id=", *network]
        if discover:
            expected.append("manifest discovered via DHT")
        expected += ["boot.json fetched", "guest UTC ", "\nVERIFIED\n",
                     "phase-verify VERIFIED, time window valid"]
        for name in ("kernel", "initramfs"):
            digest = sha(Path(lab) / "provider" / "stable" / arch / name)
            expected.append(f"phase-fetch SHA-256 verified {name} {digest}")
        expected += ["seed disk writes=0", "kexec loaded, executing"]
    expected += ["target boot_id=", *network, "switch_root to systemd",
                 "Debian 13 read-only SquashFS + tmpfs overlay", "systemd PID 1, lucidd active as lucid",
                 "http://127.0.0.1:11434/api/version ", "no failed systemd units, target disk writes=0",
                 "local WASM 17 + 25 = 42, Receipt verified: true"]
    if live_chat:
        expected.append("live LUCID public chat ")
        expected.append("gateway_reported=receipt_verified")
        expected.append("answer=42")
    for marker in expected:
        if marker not in serial_data:
            raise SystemExit("Missing ordered evidence: " + marker)
        serial_data = serial_data.split(marker, 1)[1]
    if demo in ("demo2", "demo3", "demo3-uefi"):
        arch_suffix = "" if arch == "x86_64" else "-arm64"
        dest = Path(f"/tmp/phase-boot-{demo}{arch_suffix}-serial.log")
        with tempfile.NamedTemporaryFile(dir=dest.parent, delete=False) as tmp:
            tmp.write((out / "serial.log").read_bytes())
        os.replace(tmp.name, dest)
    print("PASS", arch, demo)
    sys.exit(0)

for expected in [b"PHASE_BOOT: mode=private nowrite=true cache=false",
                 b"PHASE_BOOT: private offline", b"PHASE_BOOT: recovery ready", b"MEDIA-OK"]:
    if expected not in lines:
        raise SystemExit(f"Missing guest evidence: {expected!r}")
if any(line.startswith(b"/dev/") or b" /boot " in line for line in lines):
    raise SystemExit("Guest mounted block storage")
print("PASS", machine, "offline Private seed boot and poweroff")
PYTHON
