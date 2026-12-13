#!/bin/bash
# Run natively on the Docker host, cross-link for the guest when necessary.
set -euo pipefail
if [ "${1:-}" = pack ]; then
    cd boot
    # Keep Debian's account database and merged /usr layout intact.
    install -m644 rootfs/etc/{hostname,hosts,resolv.conf} /debian/etc/
    install -Dm644 rootfs/etc/plasm/config.json /debian/etc/plasm/config.json
    install -m755 /out/bin/lucidd /debian/usr/bin/
    install -Dm755 -t /debian/usr/lib/phase rootfs/usr/lib/phase/prepare-wasm.sh tests/guest-check.sh
    units=/debian/etc/systemd/system
    install -m644 -t "$units" rootfs/etc/systemd/system/lucidd.service tests/guest-check.service
    for unit in lucidd guest-check; do
        ln -s "../$unit.service" "$units/multi-user.target.wants/"
    done
    # Compile the same WASI addition program exercised by lucidd's API tests.
    sed -n '/fn sum_two_ints_wasm()/,/^    }/p' ../crates/lucidd/src/wasm_engine.rs |
        sed -n '/r#"(module/,/)"#,/p' | sed 's/.*r#"(module/(module/;s/"#,.*//' >/tmp/sum.wat
    wat2wasm /tmp/sum.wat -o /debian/usr/lib/phase/sum.wasm
    scripts/build-rootfs.sh --source /debian --output /out/target.squashfs
    bytes=$(stat -c %s /out/target.squashfs)
    awk -v n="$bytes" 'BEGIN {printf "Debian 13 SquashFS %d bytes (%.6f MiB)\n", n, n/1048576}'
    [ "$bytes" -lt 125829120 ] || exit 1

    provider=/out/provider/stable/$ARCH
    mkdir -p "$provider" /tmp/target/lib
    cp /out/kernel/vmlinuz-"$ARCH" "$provider/kernel"
    cp -a initramfs/. /tmp/target/
    cp -a /out/kernel/modules /tmp/target/lib/
    cp /out/target.squashfs /tmp/target/
    install -m755 scripts/switch-root.sh /tmp/target/scripts/
    BUSYBOX=/out/kernel/busybox scripts/build-initramfs.sh --source /tmp/target \
        --arch "$ARCH" --output "$provider/initramfs"
    python3 tests/pipeline.py /out "$ARCH" "$LAB_PORT"

    fdt=
    if [ "$ARCH" = arm64 ]; then fdt=/static/fdtput; fi
    make initramfs ARCH="$ARCH" BUILD_DIR=/tmp/seed PHASE_BIN_DIR=/out/bin \
        BUSYBOX=/out/kernel/busybox VM_MODULES=/out/kernel/modules PHASE_ROOT_KEY=/out/root.pub \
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
