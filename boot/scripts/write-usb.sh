#!/bin/bash
#
# Phase Boot - Cross-Platform Direct USB Burner (macOS + Linux)
# Safely writes a Phase Boot GPT UEFI image directly to an external removable USB drive
# and verifies the written bytes with a full SHA-256 readback check.
#

set -euo pipefail

RED='\033[0;31m'
GREEN='\033[0;32m'
YELLOW='\033[1;33m'
BLUE='\033[0;34m'
NC='\033[0m'

ok()   { printf '%b[OK]%b %s\n' "$GREEN" "$NC" "$1"; }
warn() { printf '%b[WARN]%b %s\n' "$YELLOW" "$NC" "$1"; }
fail() { printf '%b[ERROR]%b %s\n' "$RED" "$NC" "$1" >&2; exit 1; }
info() { printf '%b[INFO]%b %s\n' "$BLUE" "$NC" "$1"; }

IMAGE=""
DEVICE=""
FORCE=false
DRY_RUN=false
LIST_ONLY=false
ALLOW_LARGE=false
NO_EJECT=false
OS=$(uname -s)

usage() {
    cat <<EOF
Phase Boot - Direct USB Burner (macOS + Linux)

Usage: $(basename "$0") [OPTIONS]

Options:
    -i, --image PATH      Source Phase Boot .img file (required unless --list)
    -d, --device PATH     Target external USB disk (e.g., /dev/disk4 or /dev/sdb)
                          If omitted, lists eligible USB drives for interactive selection
    -l, --list            List eligible external physical USB drives and exit
    --dry-run             Run all safety checks and image hashing without writing
    --allow-large         Allow drives larger than 2 TiB (default refuses >2 TiB backup drives)
    --no-eject            Do not eject the drive after verification
    -f, --force           Skip typed device confirmation prompt
    -h, --help            Show this help message

Safety guarantees:
    - Refuses internal, virtual, disk-image, synthetic APFS, or system/root disks
    - Requires typing the exact target disk name (e.g. 'disk4') before erasing
    - Performs byte-exact post-write SHA-256 readback verification of the written image

Examples:
    $(basename "$0") --list
    $(basename "$0") --image boot/build/x86_64-usb/phase-boot-x86_64-usb.img
    $(basename "$0") --image boot/build/x86_64-usb/phase-boot-x86_64-usb.img --device /dev/disk4
EOF
    exit 0
}

while [[ $# -gt 0 ]]; do
    case "$1" in
        -i|--image)      IMAGE="${2:-}"; shift 2 ;;
        -d|--device)     DEVICE="${2:-}"; shift 2 ;;
        -l|--list)       LIST_ONLY=true; shift ;;
        --dry-run)       DRY_RUN=true; shift ;;
        --allow-large)   ALLOW_LARGE=true; shift ;;
        --no-eject)      NO_EJECT=true; shift ;;
        -f|--force)      FORCE=true; shift ;;
        -h|--help)       usage ;;
        *)               fail "Unknown option: $1" ;;
    esac
done

command -v python3 >/dev/null 2>&1 || fail "python3 is required"

#------------------------------------------------------------------------------
# Platform Device Discovery & Strict Safety Validation
#------------------------------------------------------------------------------

list_eligible_drives() {
    if [[ "$OS" == "Darwin" ]]; then
        python3 - "$ALLOW_LARGE" <<'PYTHON'
import plistlib, subprocess, sys
allow_large = sys.argv[1] == "true"
max_bytes = 2 * 1024**4
raw = subprocess.check_output(["diskutil", "list", "-plist", "external", "physical"])
data = plistlib.loads(raw)
for disk_id in data.get("WholeDisks", []):
    info_raw = subprocess.check_output(["diskutil", "info", "-plist", f"/dev/{disk_id}"])
    info = plistlib.loads(info_raw)
    if info.get("Internal", True):
        continue
    if not info.get("WholeDisk", False) or not info.get("WritableMedia", False):
        continue
    if info.get("VirtualOrPhysical") not in (None, "Physical"):
        continue
    proto = str(info.get("BusProtocol", "Unknown"))
    if proto.lower() in ("disk image", "virtual", "apfs"):
        continue
    size = int(info.get("TotalSize", 0))
    if size <= 0 or (not allow_large and size > max_bytes):
        continue
    name = str(info.get("MediaName") or info.get("IORegistryEntryName") or "USB Drive").strip()
    print(f"/dev/{disk_id}\t{size}\t{proto}\t{name}")
PYTHON
    elif [[ "$OS" == "Linux" ]]; then
        python3 - "$ALLOW_LARGE" <<'PYTHON'
import json, subprocess, sys
allow_large = sys.argv[1] == "true"
max_bytes = 2 * 1024**4
root_src = subprocess.check_output(["findmnt", "-no", "SOURCE", "/"], text=True).strip()
root_pk = subprocess.check_output(["lsblk", "-no", "PKNAME", root_src], text=True).strip() if root_src.startswith("/dev/") else ""
raw = subprocess.check_output(["lsblk", "-J", "-b", "-o", "NAME,SIZE,TYPE,RM,TRAN,MODEL,RO"], text=True)
for dev in json.loads(raw).get("blockdevices", []):
    if dev.get("type") != "disk":
        continue
    name = dev.get("name", "")
    if name == root_pk:
        continue
    if dev.get("ro") in (True, 1, "1"):
        continue
    rm = dev.get("rm") in (True, 1, "1")
    tran = str(dev.get("tran") or "").lower()
    if not rm and tran != "usb":
        continue
    size = int(dev.get("size") or 0)
    if size <= 0 or (not allow_large and size > max_bytes):
        continue
    model = str(dev.get("model") or "USB Drive").strip()
    print(f"/dev/{name}\t{size}\t{tran or 'removable'}\t{model}")
PYTHON
    else
        fail "Unsupported OS: $OS (supports macOS and Linux)"
    fi
}

validate_device() {
    local dev="$1" img_size="$2"
    if [[ "$OS" == "Darwin" ]]; then
        # Normalize /dev/rdiskN -> /dev/diskN (POSIX / macOS bash 3.2 safe)
        case "$dev" in
            /dev/rdisk*) dev="/dev/disk${dev#/dev/rdisk}" ;;
        esac
        [[ "$dev" =~ ^/dev/disk[0-9]+$ ]] || fail "macOS target must be a whole disk like /dev/disk4 (refused: $dev)"
        python3 - "$dev" "$img_size" "$ALLOW_LARGE" <<'PYTHON'
import plistlib, subprocess, sys
dev, img_size, allow_large = sys.argv[1], int(sys.argv[2]), sys.argv[3] == "true"
max_bytes = 2 * 1024**4
try:
    info = plistlib.loads(subprocess.check_output(["diskutil", "info", "-plist", dev], stderr=subprocess.DEVNULL))
except subprocess.CalledProcessError:
    sys.exit(f"Device not found: {dev}")
if info.get("Internal", True):
    sys.exit(f"REFUSED: {dev} is an INTERNAL disk")
if not info.get("WholeDisk", False):
    sys.exit(f"REFUSED: {dev} is a partition, not a whole disk")
if not info.get("WritableMedia", False):
    sys.exit(f"REFUSED: {dev} is read-only media")
if info.get("VirtualOrPhysical") not in (None, "Physical"):
    sys.exit(f"REFUSED: {dev} is not physical media ({info.get('VirtualOrPhysical')})")
proto = str(info.get("BusProtocol", "Unknown"))
if proto.lower() in ("disk image", "virtual", "apfs"):
    sys.exit(f"REFUSED: {dev} has non-USB bus protocol ({proto})")
size = int(info.get("TotalSize", 0))
if size < img_size:
    sys.exit(f"REFUSED: {dev} ({size} B) is smaller than image ({img_size} B)")
if not allow_large and size > max_bytes:
    sys.exit(f"REFUSED: {dev} is larger than 2 TiB ({size / 1e12:.2f} TB); pass --allow-large if intentional")
name = str(info.get("MediaName") or info.get("IORegistryEntryName") or "USB Drive").strip()
print(f"{dev}\t{size}\t{proto}\t{name}")
PYTHON
    elif [[ "$OS" == "Linux" ]]; then
        [[ "$dev" =~ ^/dev/[a-zA-Z0-9_-]+$ ]] || fail "Invalid Linux block device path: $dev"
        [[ -b "$dev" ]] || fail "Not a block device: $dev"
        python3 - "$dev" "$img_size" "$ALLOW_LARGE" <<'PYTHON'
import json, subprocess, sys
dev, img_size, allow_large = sys.argv[1], int(sys.argv[2]), sys.argv[3] == "true"
max_bytes = 2 * 1024**4
root_src = subprocess.check_output(["findmnt", "-no", "SOURCE", "/"], text=True).strip()
root_pk = subprocess.check_output(["lsblk", "-no", "PKNAME", root_src], text=True).strip() if root_src.startswith("/dev/") else ""
raw = subprocess.check_output(["lsblk", "-J", "-b", "-d", "-o", "NAME,SIZE,TYPE,RM,TRAN,MODEL,RO", dev], text=True)
devs = json.loads(raw).get("blockdevices", [])
if not devs:
    sys.exit(f"Device not found: {dev}")
d = devs[0]
if d.get("type") != "disk":
    sys.exit(f"REFUSED: {dev} is not a whole disk ({d.get('type')})")
if d.get("name") == root_pk:
    sys.exit(f"REFUSED: {dev} is the system root disk")
if d.get("ro") in (True, 1, "1"):
    sys.exit(f"REFUSED: {dev} is read-only")
rm = d.get("rm") in (True, 1, "1")
tran = str(d.get("tran") or "").lower()
if not rm and tran != "usb":
    sys.exit(f"REFUSED: {dev} is not removable/USB media")
size = int(d.get("size") or 0)
if size < img_size:
    sys.exit(f"REFUSED: {dev} ({size} B) is smaller than image ({img_size} B)")
if not allow_large and size > max_bytes:
    sys.exit(f"REFUSED: {dev} is larger than 2 TiB; pass --allow-large if intentional")
model = str(d.get("model") or "USB Drive").strip()
print(f"{dev}\t{size}\t{tran or 'removable'}\t{model}")
PYTHON
    else
        fail "Unsupported OS: $OS"
    fi
}

format_bytes() {
    python3 -c 'import sys; n=int(sys.argv[1]); print(f"{n/1e9:.1f} GB" if n>=1e9 else f"{n/1048576:.1f} MiB")' "$1"
}

sha256_file() {
    python3 - "$1" "$2" <<'PYTHON'
import hashlib, sys
path, limit = sys.argv[1], int(sys.argv[2])
h = hashlib.sha256()
remaining = limit
with open(path, "rb") as f:
    while remaining > 0:
        chunk = f.read(min(4 * 1024 * 1024, remaining))
        if not chunk:
            sys.exit("Unexpected EOF while hashing")
        h.update(chunk)
        remaining -= len(chunk)
print(h.hexdigest())
PYTHON
}

if [[ "$LIST_ONLY" == true ]]; then
    drives=$(list_eligible_drives || true)
    if [[ -z "$drives" ]]; then
        warn "No eligible external physical USB drives detected."
        exit 0
    fi
    info "Eligible external physical USB drives:"
    while IFS=$'\t' read -r d sz proto model; do
        printf '  %-14s %-10s [%-6s] %s\n' "$d" "$(format_bytes "$sz")" "$proto" "$model"
    done <<< "$drives"
    exit 0
fi

[[ -n "$IMAGE" ]] || fail "Image path required. Use --image PATH (or --list to see USB drives)"
[[ -f "$IMAGE" && -s "$IMAGE" ]] || fail "Image not found or empty: $IMAGE"
IMAGE_SIZE=$(python3 -c 'import os,sys; print(os.path.getsize(sys.argv[1]))' "$IMAGE")

# Verify image begins with valid Protective MBR + EFI PART GPT header
python3 - "$IMAGE" <<'PYTHON'
import sys
with open(sys.argv[1], "rb") as f:
    mbr = f.read(512)
    gpt = f.read(512)
if len(mbr) < 512 or mbr[510:512] != b"\x55\xAA":
    sys.exit("Image does not have a valid MBR boot signature (0x55AA)")
if len(gpt) < 512 or gpt[0:8] != b"EFI PART":
    sys.exit("Image does not have a valid GPT header ('EFI PART') at LBA 1")
PYTHON
ok "Verified GPT UEFI image: $IMAGE ($(format_bytes "$IMAGE_SIZE"))"

# Select device interactively if omitted
if [[ -z "$DEVICE" ]]; then
    drives=$(list_eligible_drives || true)
    [[ -n "$drives" ]] || fail "No eligible external physical USB drives detected. Plug in a USB drive and try again."
    echo ""
    info "Select target external USB drive:"
    idx=0
    declare -a dev_list=()
    while IFS=$'\t' read -r d sz proto model; do
        idx=$((idx + 1))
        dev_list+=("$d")
        printf '  [%d] %-14s %-10s [%-6s] %s\n' "$idx" "$d" "$(format_bytes "$sz")" "$proto" "$model"
    done <<< "$drives"
    echo ""
    read -r -p "Enter drive number (1-${idx}, or q to quit): " choice
    [[ "$choice" =~ ^[0-9]+$ ]] && (( choice >= 1 && choice <= idx )) || fail "Aborted"
    DEVICE="${dev_list[$((choice - 1))]}"
fi

# Normalize & strictly validate the target device
validated=$(validate_device "$DEVICE" "$IMAGE_SIZE") || fail "Target device failed safety validation"
IFS=$'\t' read -r DEVICE DEV_SIZE DEV_PROTO DEV_MODEL <<< "$validated"
ok "Safety checks passed: $DEVICE ($(format_bytes "$DEV_SIZE"), $DEV_PROTO, $DEV_MODEL)"

info "Computing source image SHA-256..."
IMAGE_SHA=$(sha256_file "$IMAGE" "$IMAGE_SIZE")
ok "Source SHA-256: $IMAGE_SHA"

if [[ "$OS" == "Darwin" ]]; then
    RAW_DEVICE="/dev/rdisk${DEVICE#/dev/disk}"
else
    RAW_DEVICE="$DEVICE"
fi

if [[ "$DRY_RUN" == true ]]; then
    echo ""
    ok "DRY RUN PASSED — no bytes written."
    info "Would unmount $DEVICE, write $IMAGE -> $RAW_DEVICE, verify SHA-256 ($IMAGE_SHA), and eject."
    exit 0
fi

# Require explicit typed confirmation of the exact disk basename
if [[ "$FORCE" != true ]]; then
    dev_base=$(basename "$DEVICE")
    echo ""
    warn "===================================================="
    warn "  WARNING: ALL DATA ON $DEVICE WILL BE DESTROYED"
    warn "===================================================="
    echo "  Image:  $IMAGE ($(format_bytes "$IMAGE_SIZE"))"
    echo "  Device: $DEVICE — $DEV_MODEL ($(format_bytes "$DEV_SIZE"), $DEV_PROTO)"
    echo ""
    read -r -p "Type '${dev_base}' to confirm erasing $DEVICE: " confirm
    [[ "$confirm" == "$dev_base" ]] || fail "Confirmation mismatch — aborted cleanly."
fi

# Unmount & Write
if [[ "$OS" == "Darwin" ]]; then
    info "Unmounting $DEVICE..."
    diskutil unmountDisk force "$DEVICE" >/dev/null
    info "Writing image to $RAW_DEVICE (sudo required for raw disk write)..."
    if command -v pv >/dev/null 2>&1; then
        pv -s "$IMAGE_SIZE" -tpreb "$IMAGE" | sudo dd of="$RAW_DEVICE" bs=1m conv=sync 2>/dev/null
    else
        sudo dd if="$IMAGE" of="$RAW_DEVICE" bs=1m conv=sync status=progress
    fi
    sync
    ok "Write complete. Verifying written bytes via SHA-256 readback..."
    # Re-unmount in case macOS automounted the freshly written FAT32 ESP
    diskutil unmountDisk force "$DEVICE" >/dev/null 2>&1 || true
    DEVICE_SHA=$(sudo python3 - "$RAW_DEVICE" "$IMAGE_SIZE" <<'PYTHON'
import hashlib, sys
path, limit = sys.argv[1], int(sys.argv[2])
h = hashlib.sha256()
remaining = limit
with open(path, "rb", buffering=0) as f:
    while remaining > 0:
        # Raw macOS /dev/rdiskN requires sector-aligned reads; slice the final chunk.
        chunk = f.read(1024 * 1024)
        if not chunk:
            sys.exit("Unexpected EOF during readback verification")
        take = min(len(chunk), remaining)
        h.update(chunk[:take])
        remaining -= take
print(h.hexdigest())
PYTHON
)
else
    info "Unmounting any mounted partitions on $DEVICE..."
    for part in "${DEVICE}"*[0-9]; do
        [[ -b "$part" ]] && sudo umount "$part" 2>/dev/null || true
    done
    info "Writing image to $RAW_DEVICE (sudo required)..."
    if command -v pv >/dev/null 2>&1; then
        pv -s "$IMAGE_SIZE" -tpreb "$IMAGE" | sudo dd of="$RAW_DEVICE" bs=4M conv=fsync 2>/dev/null
    else
        sudo dd if="$IMAGE" of="$RAW_DEVICE" bs=4M status=progress conv=fsync
    fi
    sync
    ok "Write complete. Verifying written bytes via SHA-256 readback..."
    DEVICE_SHA=$(sudo python3 - "$RAW_DEVICE" "$IMAGE_SIZE" <<'PYTHON'
import hashlib, sys
path, limit = sys.argv[1], int(sys.argv[2])
h = hashlib.sha256()
remaining = limit
with open(path, "rb") as f:
    while remaining > 0:
        chunk = f.read(min(4 * 1024 * 1024, remaining))
        if not chunk:
            sys.exit("Unexpected EOF during readback verification")
        h.update(chunk)
        remaining -= len(chunk)
print(h.hexdigest())
PYTHON
)
fi

info "Source SHA-256: $IMAGE_SHA"
info "USB    SHA-256: $DEVICE_SHA"
[[ "$IMAGE_SHA" == "$DEVICE_SHA" ]] || fail "SHA-256 verification MISMATCH! Do not boot this USB drive."
ok "SHA-256 readback verification PASSED!"

if [[ "$NO_EJECT" != true ]]; then
    if [[ "$OS" == "Darwin" ]]; then
        diskutil eject "$DEVICE" >/dev/null && ok "Safely ejected $DEVICE"
    else
        sudo eject "$DEVICE" 2>/dev/null || true
        ok "Sync complete; safe to unplug $DEVICE"
    fi
fi

echo ""
ok "Phase Boot USB is ready to boot!"
echo "  1. Plug into an x86_64 UEFI PC, laptop, or Intel Mac (wired Ethernet recommended)"
echo "  2. Open BIOS/UEFI boot menu (F12 / F8 / Esc / Option) — ensure Secure Boot is disabled"
echo "  3. Select the UEFI USB entry -> Phase Boot"
