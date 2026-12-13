#!/bin/sh
# Run from any directory. Never invoke the USB writers, mount or real kexec.
set -eu
cd "$(dirname "$0")/../.."
work=$(mktemp -d "${TMPDIR:-/tmp}/phase-smoke.XXXXXXXX")
trap 'rm -rf "$work"' EXIT
unset PYTHONOPTIMIZE
export LLVM_PROFILE_FILE="$work/profile-%p-%m.profraw"
export SOURCE_DATE_EPOCH=${SOURCE_DATE_EPOCH:-1797096705}

find boot -path boot/build -prune -o -type f \
    \( -name '*.sh' -o -name init -o -name '*.script' -o -name profile \) -print > "$work/scripts"
while IFS= read -r file; do
    # macOS sh also understands the existing Bash build tools. On dash-based
    # Linux check those under Bash when sh rejects e.g. Bash arrays.
    if ! sh -n "$file" 2>"$work/errors"; then
        grep -q '^#!/bin/bash' "$file" || { cat "$work/errors" >&2; exit 1; }
        bash --posix -n "$file"
    fi
    if grep -q '^#!/bin/bash' "$file"; then bash -n "$file"; fi
done < "$work/scripts"
echo "PASS syntax ($(wc -l < "$work/scripts" | tr -d ' ') shell files)"

(
    . ./boot/initramfs/init
    uname() { echo "$cpu"; }
    cpu=x86_64
    parse_cmdline 'phase.mode=local phase.cache=true phase.channel=testing phase.provider=http://10.0.2.2'
    [ "$PHASE_MODE:$PHASE_CHANNEL:$PHASE_CACHE:$PHASE_NOWRITE" = local:testing:true:false ]
    [ "$PHASE_PROVIDER" = http://10.0.2.2 ]
    [ "$PHASE_CONSOLES" = console=ttyS0,115200 ]
    cpu=aarch64
    parse_cmdline 'phase.mode=internet'
    [ "$PHASE_CONSOLES:$PHASE_ARCH" = console=ttyAMA0,115200:arm64 ]
    parse_cmdline 'console=tty0 console=ttyUSB0,9600 phase.mode=local'
    [ "$PHASE_CONSOLES" = 'console=tty0 console=ttyUSB0,9600' ]
    if parse_cmdline 'phase.mode=private phase.mode=internet'; then exit 1; fi
    if parse_cmdline 'phase.nowrite=maybe'; then exit 1; fi
    if parse_cmdline 'console=ttyS0" phase.mode=local'; then exit 1; fi
    echo "PASS cmdline, conflicting flags and serial consoles"

    # A separate executable works in POSIX shells which reject hyphenated functions.
    cat > "$work/phase-discover" <<'SH'
#!/bin/sh
printf '%s\n' "$@" > "$0.args"
echo https://example.invalid/boot.json
SH
    chmod +x "$work/phase-discover"
    PATH=$work:$PATH
    parse_cmdline 'phase.mode=internet phase.bootstrap=/dns4/bootstrap.invalid/tcp/1234'
    run_discovery >/dev/null
    grep -qx -- '--bootstrap' "$work/phase-discover.args"
    grep -qx '/dns4/bootstrap.invalid/tcp/1234' "$work/phase-discover.args"
    if grep -qx -- '--local-provider' "$work/phase-discover.args"; then exit 1; fi
    parse_cmdline 'phase.mode=local'
    if run_discovery >/dev/null; then exit 1; fi
    parse_cmdline 'phase.mode=local phase.bootstrap=/ip4/203.0.113.7/tcp/4001/p2p/12D3KooWTest'
    if run_discovery >/dev/null; then exit 1; fi
    parse_cmdline 'phase.mode=local phase.bootstrap=/ip4/10.0.2.2/tcp/4001/p2p/12D3KooWTest'
    PHASE_BOOTSTRAP_PEERS=/ip4/203.0.113.7/tcp/4001/p2p/12D3KooWEnv run_discovery >/dev/null
    grep -qx -- '--local-provider' "$work/phase-discover.args"
    grep -qx -- '--bootstrap' "$work/phase-discover.args"
    grep -qx '/ip4/10.0.2.2/tcp/4001/p2p/12D3KooWTest' "$work/phase-discover.args"
    parse_cmdline 'phase.mode=private phase.bootstrap=/dns4/bootstrap.invalid/tcp/1234 phase.livechat=1'
    [ -z "$PHASE_BOOTSTRAP" ] && [ -z "$PHASE_LIVECHAT" ]
    if run_discovery >/dev/null; then exit 1; fi
    echo "PASS Internet/Local DHT discovery policy and Private isolation"

    # Exercise main, replacing every system action with a log or a failure.
    read_cmdline() {
        [ ! -s "$work/mounts" ] || return 1
        cmdline="phase.mode=$test_mode phase.cache=true $flags"
    }
    mount() { echo "$*" >> "$work/mounts"; }
    load_modules() { echo modules >> "$work/network"; }
    setup_network() { echo setup >> "$work/network"; NETWORK_STATUS=DOWN; return 1; }
    boot_from_provider() { echo provider >> "$work/network"; return 1; }
    print_banner() { :; }
    for test_mode in private local internet; do
        : > "$work/mounts"
        : > "$work/network"
        case $test_mode in
            private) flags="phase.nowrite=false phase.provider=http://10.0.2.2" ;;
            *) flags="phase.nowrite=true phase.nowrite=false" ;;
        esac
        main > "$work/main"
        [ "$PHASE_MODE" = "$test_mode" ]
        [ "$PHASE_NOWRITE:$PHASE_CACHE" = true:false ]
        [ "$(wc -l < "$work/mounts")" -eq 4 ]
        if grep -Ev '^-t (sysfs sysfs /sys|devtmpfs devtmpfs /dev|tmpfs -o [^ ]* tmpfs /(run|tmp))$' "$work/mounts"; then exit 1; fi
        if [ "$test_mode" = private ]; then
            [ ! -s "$work/network" ]
            [ -z "$PHASE_PROVIDER" ]
        fi
        echo "PASS $test_mode no-write path"
    done
)
if grep -En '/boot/|MARKERS.txt|BOOT_SUCCESS|/dev/(sd|vd|nvme|mmcblk)|mount .*vfat' boot/initramfs/init; then exit 1; fi

(
    . ./boot/initramfs/scripts/net-wired.sh
    NETWORK_DIR=$work
    LOG_FILE=$work/wired.log
    find_wired_interfaces() { echo eth0; }
    bring_up_interface() { echo link >> "$work/links"; }
    request_dhcp() { echo dhcp >> "$work/links"; }
    get_ip_address() { echo 192.168.1.40; }
    ping() { echo "$*" >> "$work/probes"; return 1; }
    PHASE_MODE=private
    if main; then exit 1; fi
    [ ! -e "$work/links" ]
    PHASE_MODE=local
    main > "$work/net"
    [ "$(cat "$work/network.status")" = up ]
    [ ! -e "$work/probes" ]
    echo "PASS Private offline and Local DHCP without external probes"
)

python3 - <<'PYTHON'
from pathlib import Path
import re

for file, arch, serial in [("grub.cfg", "x86_64", "ttyS0"), ("grub-arm64.cfg", "arm64", "ttyAMA0")]:
    config = (Path("boot/esp/EFI/BOOT") / file).read_text()
    assert "--fs-uuid" not in config and "--label" not in config
    assert f"--file /vmlinuz-{arch}" in config
    entries = re.findall(r'menuentry "([^"]+)" \{(.*?)\n\}', config, re.S)
    assert len(entries) == 3
    for mode, (title, body) in zip(["internet", "local", "private"], entries):
        private = mode == "private"
        assert mode in title.lower()
        options = re.findall(r"^\s*linux (.+)$", body, re.M)
        assert len(options) == 1 and options[0].startswith(f"/vmlinuz-{arch} ")
        assert f"initrd /initramfs-{arch}.img" in body
        loader = Path(f"boot/esp/loader/entries/{mode}.conf").read_text()
        for line in [options[0], re.search(r"^options (.+)$", loader, re.M)[1]]:
            for name, value in [("mode", mode), ("nowrite", str(private).lower()),
                                ("cache", str(not private).lower())]:
                assert re.findall(rf"\bphase\.{name}=(\S+)", line) == [value], line
        assert f"console={serial},115200" in options[0]
    print("PASS", file, "and loader policy")
PYTHON

for image in first second; do
    boot/scripts/build-initramfs.sh --no-busybox --output "$work/$image.img" > "$work/$image.log"
done
cmp "$work/first.img" "$work/second.img"
SOURCE_DATE_EPOCH=$(((SOURCE_DATE_EPOCH + 1) % 4294967296)) \
    boot/scripts/build-initramfs.sh --no-busybox --output "$work/other.img" > "$work/other.log"
if cmp -s "$work/first.img" "$work/other.img"; then echo 'Epoch ignored' >&2; exit 1; fi
gzip -dc "$work/first.img" > "$work/initramfs.cpio"
cpio -it < "$work/initramfs.cpio" > "$work/entries"
grep -qx init "$work/entries"
grep -qx dev/console "$work/entries"
python3 - "$work/initramfs.cpio" <<'PYTHON'
import hashlib
import os
from pathlib import Path
import sys
path = Path(sys.argv[1])
data = path.read_bytes()
pos = 0
while True:
    assert data[pos:pos+6] == b"070701"
    fields = [int(data[i:i+8], 16) for i in range(pos+6, pos+110, 8)]
    assert fields[2:4] == [0, 0] and fields[5] == int(os.environ["SOURCE_DATE_EPOCH"])
    pos += 110
    if data[pos:pos+fields[11]] == b"TRAILER!!!\0":
        break
    pos = ((pos + fields[11] + 3) & ~3) + ((fields[6] + 3) & ~3)
print("PASS deterministic newc", hashlib.sha256((path.parent / "first.img").read_bytes()).hexdigest())
PYTHON

cargo build --locked -p plasm --bin phase-verify --bin phase-fetch
target=$(cargo metadata --no-deps --format-version=1 --locked | python3 -c 'import sys,json; print(json.load(sys.stdin)["target_directory"])')
PATH="$target/debug:$PATH" python3 boot/tests/pipeline.py "$work"
