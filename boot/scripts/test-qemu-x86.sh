#!/bin/bash
#
# Phase Boot - QEMU x86_64 Test Script
# Boots Phase Boot image in QEMU with UEFI
#

set -e

#------------------------------------------------------------------------------
# Color Output
#------------------------------------------------------------------------------

RED='\033[0;31m'
GREEN='\033[0;32m'
YELLOW='\033[1;33m'
BLUE='\033[0;34m'
NC='\033[0m'

ok()    { echo -e "${GREEN}[OK]${NC} $1"; }
warn()  { echo -e "${YELLOW}[WARN]${NC} $1"; }
fail()  { echo -e "${RED}[ERROR]${NC} $1"; exit 1; }
info()  { echo -e "${BLUE}[INFO]${NC} $1"; }

#------------------------------------------------------------------------------
# Configuration
#------------------------------------------------------------------------------

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
BOOT_DIR="$(dirname "$SCRIPT_DIR")"

IMAGE="${BOOT_DIR}/build/phase-boot-x86_64.img"
MEMORY="2G"
CPUS="2"
ENABLE_KVM=true
SERIAL_OUTPUT=false
GRAPHICS=true
DRY_RUN=false

# OVMF/EDK2 firmware paths (Linux and macOS Homebrew locations)
OVMF_PATHS=(
    "/usr/share/ovmf/OVMF.fd"
    "/usr/share/OVMF/OVMF_CODE.fd"
    "/usr/share/edk2/ovmf/OVMF_CODE.fd"
    "/usr/share/qemu/OVMF.fd"
    "/opt/homebrew/share/qemu/edk2-x86_64-code.fd"
    "/usr/local/share/qemu/edk2-x86_64-code.fd"
)

#------------------------------------------------------------------------------
# Usage
#------------------------------------------------------------------------------

usage() {
    cat <<EOF
Phase Boot - QEMU x86_64 Test Script

Usage: $(basename "$0") [OPTIONS]

Options:
    -i, --image PATH      Disk image to boot [default: build/phase-boot-x86_64.img]
    -m, --memory SIZE     RAM size (e.g., 2G, 4G) [default: 2G]
    -c, --cpus NUM        Number of CPUs [default: 2]
    --no-kvm              Disable KVM acceleration
    --serial              Enable serial console output
    --no-graphics         Disable graphical output (serial only)
    --dry-run             Validate requirements and print QEMU command without booting
    -h, --help            Show this help message

Example:
    $(basename "$0") --image phase-boot.img --memory 4G
EOF
    exit 0
}

#------------------------------------------------------------------------------
# Parse Arguments
#------------------------------------------------------------------------------

while [[ $# -gt 0 ]]; do
    case $1 in
        -i|--image)       IMAGE="$2"; shift 2 ;;
        -m|--memory)      MEMORY="$2"; shift 2 ;;
        -c|--cpus)        CPUS="$2"; shift 2 ;;
        --no-kvm)         ENABLE_KVM=false; shift ;;
        --serial)         SERIAL_OUTPUT=true; shift ;;
        --no-graphics)    GRAPHICS=false; shift ;;
        --dry-run)        DRY_RUN=true; shift ;;
        -h|--help)        usage ;;
        *)                fail "Unknown option: $1" ;;
    esac
done

#------------------------------------------------------------------------------
# Find OVMF Firmware
#------------------------------------------------------------------------------

find_ovmf() {
    for path in "${OVMF_PATHS[@]}"; do
        if [[ -f "$path" ]]; then
            echo "$path"
            return 0
        fi
    done
    return 1
}

#------------------------------------------------------------------------------
# Check Requirements
#------------------------------------------------------------------------------

check_requirements() {
    info "Checking requirements..."

    # Check QEMU
    if ! command -v qemu-system-x86_64 &>/dev/null; then
        fail "qemu-system-x86_64 not found. Install qemu-system-x86"
    fi
    ok "qemu-system-x86_64 found"

    # Check OVMF
    local ovmf
    if ovmf=$(find_ovmf); then
        ok "OVMF firmware found: $ovmf"
        OVMF_FW="$ovmf"
    else
        fail "OVMF firmware not found. Install ovmf package"
    fi

    # Check image
    if [[ ! -f "$IMAGE" ]]; then
        fail "Disk image not found: $IMAGE"
    fi
    ok "Disk image found: $IMAGE"

    # Check KVM
    if [[ "$ENABLE_KVM" == "true" ]]; then
        if [[ -r /dev/kvm ]]; then
            ok "KVM available"
        else
            warn "KVM not available, falling back to software emulation"
            ENABLE_KVM=false
        fi
    fi
}

#------------------------------------------------------------------------------
# Build QEMU Command
#------------------------------------------------------------------------------

build_qemu_cmd() {
    QEMU_ARGS=(
        qemu-system-x86_64
        -machine q35
        -smp "$CPUS"
        -m "$MEMORY"
    )

    # CPU and acceleration
    if [[ "$ENABLE_KVM" == "true" ]]; then
        QEMU_ARGS+=(-enable-kvm -cpu host)
    else
        QEMU_ARGS+=(-cpu qemu64)
    fi

    # UEFI firmware
    QEMU_ARGS+=(-bios "$OVMF_FW")

    # Disk
    QEMU_ARGS+=(-drive "file=$IMAGE,format=raw,if=virtio")

    # Network (user mode with DHCP)
    QEMU_ARGS+=(-netdev user,id=net0 -device virtio-net-pci,netdev=net0)

    # Display
    if [[ "$GRAPHICS" == "true" ]]; then
        if [[ "$(uname -s)" == "Darwin" ]]; then
            QEMU_ARGS+=(-display cocoa)
        else
            QEMU_ARGS+=(-display gtk)
        fi
    else
        QEMU_ARGS+=(-nographic)
    fi

    # Serial
    if [[ "$SERIAL_OUTPUT" == "true" ]] || [[ "$GRAPHICS" == "false" ]]; then
        QEMU_ARGS+=(-serial mon:stdio)
    fi

    # USB (for keyboard/mouse)
    QEMU_ARGS+=(-usb -device usb-kbd -device usb-mouse)
}

#------------------------------------------------------------------------------
# Main
#------------------------------------------------------------------------------

echo "Phase Boot - QEMU x86_64 Test"
echo "=============================="
echo ""

check_requirements

echo ""
info "Configuration:"
echo "  Image:   $IMAGE"
echo "  Memory:  $MEMORY"
echo "  CPUs:    $CPUS"
echo "  KVM:     $ENABLE_KVM"
echo "  OVMF:    $OVMF_FW"
echo ""

# Build and show command
build_qemu_cmd
info "QEMU command:"
echo "  ${QEMU_ARGS[*]}"
echo ""

if [[ "$DRY_RUN" == "true" ]]; then
    ok "Dry run complete (QEMU not launched)."
    exit 0
fi

# Run QEMU
info "Starting QEMU..."
echo ""
echo "============================================"
echo "  Press Ctrl+A, X to exit QEMU (serial mode)"
echo "  Close window to exit (graphical mode)"
echo "============================================"
echo ""

exec "${QEMU_ARGS[@]}"
