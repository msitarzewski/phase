#!/bin/bash
# Run natively on the Docker host, cross-link for the guest when necessary.
set -euo pipefail
if [ "${1:-}" = pack ]; then
    cd boot
    # Keep Debian's account database and merged /usr layout intact.
    install -m644 rootfs/etc/{hostname,hosts,resolv.conf} /debian/etc/
    install -Dm644 rootfs/etc/plasm/config.json /debian/etc/plasm/config.json
    install -m755 /out/bin/lucidd /debian/usr/bin/
    install -Dm755 -t /debian/usr/lib/phase rootfs/usr/lib/phase/prepare-wasm.sh rootfs/usr/lib/phase/phase-console-tui.sh tests/guest-check.sh
    install -Dm755 initramfs/scripts/net-wifi.sh /debian/usr/lib/phase/net-wifi.sh
    install -Dm755 initramfs/usr/share/udhcpc/default.script /debian/usr/share/udhcpc/default.script
    install -Dm755 /out/kernel/busybox /debian/usr/lib/phase/busybox
    mkdir -p /debian/usr/local/bin
    ln -sf /usr/lib/phase/busybox /debian/usr/local/bin/ip
    ln -sf /usr/lib/phase/busybox /debian/usr/local/bin/udhcpc
    ln -sf /usr/lib/phase/busybox /debian/usr/local/bin/pkill
    units=/debian/etc/systemd/system
    install -m644 -t "$units" rootfs/etc/systemd/system/lucidd.service rootfs/etc/systemd/system/phase-tui.service tests/guest-check.service
    for unit in lucidd guest-check phase-tui; do
        ln -sf "../$unit.service" "$units/multi-user.target.wants/"
    done
    # Compile the same WASI addition program exercised by lucidd's API tests.
    sed -n '/fn sum_two_ints_wasm()/,/^    }/p' ../crates/lucidd/src/wasm_engine.rs |
        sed -n '/r#"(module/,/)"#,/p' | sed 's/.*r#"(module/(module/;s/"#,.*//' >/tmp/sum.wat
    wat2wasm /tmp/sum.wat -o /debian/usr/lib/phase/sum.wasm
    scripts/build-rootfs.sh --source /debian --output /out/target.squashfs
    bytes=$(stat -c %s /out/target.squashfs)
    awk -v n="$bytes" 'BEGIN {printf "Debian 13 SquashFS %d bytes (%.6f MiB)\n", n, n/1048576}'
    [ "$bytes" -lt 125829120 ] || exit 1

    # Stage wpa_supplicant + iw + minimal Debian shared libraries for bare-metal USB Wi-Fi.
    wifi_stage=
    fw_stage=
    if [ -d /out/kernel/firmware ]; then
        fw_stage=/out/kernel/firmware
        wifi_stage=/tmp/wifi-stage
        rm -rf "$wifi_stage"
        mkdir -p "$wifi_stage/usr/sbin" "$wifi_stage/lib" "$wifi_stage/lib64"
        python3 - /debian "$wifi_stage" <<'PYTHON'
import os, pathlib, re, shutil, subprocess, sys
root = pathlib.Path(sys.argv[1])
dst = pathlib.Path(sys.argv[2])
bins = ["usr/sbin/wpa_supplicant", "usr/sbin/wpa_cli", "usr/sbin/iw"]
queue = []
for rel in bins:
    src = root / rel
    if src.exists():
        out = dst / rel
        out.parent.mkdir(parents=True, exist_ok=True)
        shutil.copy2(src, out)
        queue.append(src)
seen = set()
search_dirs = [
    root / "usr/lib/x86_64-linux-gnu",
    root / "lib/x86_64-linux-gnu",
    root / "usr/lib/aarch64-linux-gnu",
    root / "lib/aarch64-linux-gnu",
    root / "usr/lib",
    root / "lib",
    root / "lib64",
]
while queue:
    cur = queue.pop()
    out = subprocess.check_output(["readelf", "-d", "-l", str(cur)], text=True, errors="ignore")
    needed = re.findall(r"\(NEEDED\)\s+Shared library:\s+\[([^\]]+)\]", out)
    interp = re.findall(r"\[Requesting program interpreter:\s+([^\]]+)\]", out)
    for ip in interp:
        ip_rel = ip.lstrip("/")
        src_ip = (root / ip_rel).resolve()
        if src_ip.exists():
            target_ip = dst / ip_rel
            target_ip.parent.mkdir(parents=True, exist_ok=True)
            if not target_ip.exists():
                shutil.copy2(src_ip, target_ip)
    for lib in needed:
        if lib in seen:
            continue
        seen.add(lib)
        for d in search_dirs:
            cand = d / lib
            if cand.exists():
                real = cand.resolve()
                rel_dir = d.relative_to(root)
                out_lib = dst / rel_dir / lib
                out_lib.parent.mkdir(parents=True, exist_ok=True)
                if not out_lib.exists():
                    shutil.copy2(real, out_lib)
                queue.append(real)
                break
PYTHON
    fi

    provider=/out/provider/stable/$ARCH
    mkdir -p "$provider" /tmp/target/lib
    cp /out/kernel/vmlinuz-"$ARCH" "$provider/kernel"
    cp -a initramfs/. /tmp/target/
    cp -a /out/kernel/modules /tmp/target/lib/
    if [ -n "$fw_stage" ]; then
        cp -a "$fw_stage" /tmp/target/lib/firmware
        cp -a "$wifi_stage/." /tmp/target/
    fi
    cp /out/target.squashfs /tmp/target/
    install -m755 scripts/switch-root.sh /tmp/target/scripts/
    BUSYBOX=/out/kernel/busybox scripts/build-initramfs.sh --source /tmp/target \
        --arch "$ARCH" --output "$provider/initramfs"
    python3 tests/pipeline.py /out "$ARCH" "$LAB_PORT"

    fdt=
    if [ "$ARCH" = arm64 ]; then fdt=/static/fdtput; fi
    make initramfs ARCH="$ARCH" BUILD_DIR=/tmp/seed PHASE_BIN_DIR=/out/bin \
        BUSYBOX=/out/kernel/busybox VM_MODULES=/out/kernel/modules \
        VM_FIRMWARE="$fw_stage" WIFI_STAGE="$wifi_stage" \
        PHASE_ROOT_KEY=/out/root.pub \
        KEXEC_BIN=/static/kexec FDTPUT_BIN="$fdt" JQ_BIN=/static/jq
    cp "/tmp/seed/initramfs/initramfs-$ARCH.img" /out/seed.img
    exit 0
fi

target=$CPU-unknown-linux-musl
suffix=${target//-/_}
export "CC_$suffix=$CPU-linux-gnu-gcc" "CXX_$suffix=$CPU-linux-gnu-g++" \
    "AR_$suffix=$CPU-linux-gnu-ar" "CARGO_TARGET_${suffix^^}_LINKER=$CPU-linux-gnu-gcc"
cargo build --locked --release --target "$target" -p plasm -p lucidd \
    --bin phase-discover --bin phase-verify --bin phase-fetch --bin lucidd
install -Dm755 -t /out/bin "$CARGO_TARGET_DIR/$target/release/"{phase-discover,phase-verify,phase-fetch,lucidd}
