#!/bin/bash
#
# Phase Boot - Release Builder
# Orchestrates complete release build for all architectures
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

VERSION=""
RELEASE_DIR="${BOOT_DIR}/build/release"
ARCHES=("x86_64" "arm64")
BUILD_USB=true
BUILD_QCOW2=true
SKIP_EXISTING=false
IMAGE_SIZE="4G"

# Verified Internet Boot signing (sign-release.py). Off unless --signing-key.
SIGNING_KEY=""
DELEGATION=""
ROOT_PUB=""
GENERATION=""
CHANNEL="stable"
VALID_DAYS="14"
MIRRORS=()
TARGETS_DIR=""
USB_IMAGE_DIR=""
SIGN_ONLY=false
SIGNED_ARCHES=()

# Build counts
TOTAL_BUILDS=0
SUCCESSFUL_BUILDS=0
FAILED_BUILDS=0

#------------------------------------------------------------------------------
# Usage
#------------------------------------------------------------------------------

usage() {
    cat <<EOF
Phase Boot - Release Builder

Creates complete release build for all architectures:
  - USB images (raw disk images)
  - QCOW2 images (for virtualization)
  - Checksums (SHA256)
  - Release notes template

Usage: $(basename "$0") [OPTIONS]

Options:
    -v, --version TAG     Version tag (e.g., m5, v0.1.0) [required]
    -a, --arch ARCH       Build only specific architecture (x86_64, arm64)
    -d, --dir PATH        Release output directory [default: build/release]
    -s, --size SIZE       Image size [default: 4G]
    --no-usb              Skip USB image build
    --no-qcow2            Skip QCOW2 image build
    --skip-existing       Skip builds if output files exist
    -h, --help            Show this help message

Verified Internet Boot signing (boot/scripts/sign-release.py, Ed25519 via openssl):
    --signing-key PEM     Delegated release key; enables signing per architecture
    --delegation PATH     Root-signed delegation.json for that key (published with boot.json)
    --root-pub PATH       root.pub: check the chain before signing and verify the result
    --generation N        Monotonic manifest generation (manifest_version) [required]
    --mirror URL          HTTPS mirror root (repeat in priority order) [required]
    --channel NAME        stable, testing or nightly [default: stable]
    --valid-days N        Manifest lifetime in days [default: 14]
    --targets-dir DIR     Target tree DIR/CHANNEL/ARCH/{kernel,initramfs[,rootfs]}
                          [default: build/ARCH/provider, then build/ARCH-usb/provider]
    --usb-image-dir DIR   Publish and sign DIR/phase-boot-ARCH-usb.img
                          [default: build/ARCH-usb/internet/ when present]
    --sign-only           Skip USB/QCOW2 builds; only stage and sign
    SIGN_EPOCH            Signing time (default: now), independent of SOURCE_DATE_EPOCH

Release Structure:
    build/release/
    ├── phase-boot-VERSION-x86_64.img
    ├── phase-boot-VERSION-x86_64.img.sha256
    ├── phase-boot-VERSION-x86_64.qcow2
    ├── phase-boot-VERSION-x86_64.qcow2.sha256
    ├── phase-boot-VERSION-arm64.img
    ├── phase-boot-VERSION-arm64.img.sha256
    ├── phase-boot-VERSION-arm64.qcow2
    ├── phase-boot-VERSION-arm64.qcow2.sha256
    ├── stable/ARCH/      (with --signing-key: rsync to a boot mirror's artifacts dir)
    │   ├── boot.json, dht-record.json, delegation.json
    │   ├── kernel, initramfs
    │   └── phase-boot-ARCH-usb.img{,.sha256,.sig}
    ├── SHA256SUMS
    └── RELEASE_NOTES.md

Example:
    $(basename "$0") --version m5
    $(basename "$0") --version v0.1.0 --arch x86_64
    $(basename "$0") --version v0.2.0 --arch x86_64 --sign-only \\
        --signing-key release.pem --delegation delegation.json --root-pub root.pub \\
        --generation 3 --mirror https://boot.phasebased.net --mirror https://eu.boot.phasebased.net
EOF
    exit 0
}

#------------------------------------------------------------------------------
# Parse Arguments
#------------------------------------------------------------------------------

while [[ $# -gt 0 ]]; do
    case $1 in
        -v|--version)       VERSION="$2"; shift 2 ;;
        -a|--arch)          ARCHES=("$2"); shift 2 ;;
        -d|--dir)           RELEASE_DIR="$2"; shift 2 ;;
        -s|--size)          IMAGE_SIZE="$2"; shift 2 ;;
        --no-usb)           BUILD_USB=false; shift ;;
        --no-qcow2)         BUILD_QCOW2=false; shift ;;
        --skip-existing)    SKIP_EXISTING=true; shift ;;
        --signing-key)      SIGNING_KEY="$2"; shift 2 ;;
        --delegation)       DELEGATION="$2"; shift 2 ;;
        --root-pub)         ROOT_PUB="$2"; shift 2 ;;
        --generation)       GENERATION="$2"; shift 2 ;;
        --mirror)           MIRRORS+=("$2"); shift 2 ;;
        --channel)          CHANNEL="$2"; shift 2 ;;
        --valid-days)       VALID_DAYS="$2"; shift 2 ;;
        --targets-dir)      TARGETS_DIR="$2"; shift 2 ;;
        --usb-image-dir)    USB_IMAGE_DIR="$2"; shift 2 ;;
        --sign-only)        SIGN_ONLY=true; BUILD_USB=false; BUILD_QCOW2=false; shift ;;
        -h|--help)          usage ;;
        *)                  fail "Unknown option: $1" ;;
    esac
done

# Validate
[[ -z "$VERSION" ]] && fail "Version tag required. Use --version TAG"
if [[ -z "$SIGNING_KEY" ]] && [[ -n "$DELEGATION$ROOT_PUB$GENERATION$TARGETS_DIR$USB_IMAGE_DIR" ||
                                ${#MIRRORS[@]} -gt 0 || "$SIGN_ONLY" == "true" ]]; then
    fail "Signing options require --signing-key"
fi
if [[ "$BUILD_USB" == "false" && "$BUILD_QCOW2" == "false" && -z "$SIGNING_KEY" ]]; then
    fail "At least one build type required (USB or QCOW2), or --signing-key"
fi
if [[ -n "$SIGNING_KEY" ]]; then
    [[ -f "$SIGNING_KEY" ]] || fail "Signing key not found: $SIGNING_KEY"
    [[ "$GENERATION" =~ ^[1-9][0-9]{0,17}$ ]] || fail "--generation must be a positive integer"
    [[ ${#MIRRORS[@]} -gt 0 ]] || fail "--signing-key requires at least one --mirror"
    [[ "$CHANNEL" =~ ^(stable|testing|nightly)$ ]] || fail "Invalid channel: $CHANNEL"
    [[ "$VALID_DAYS" =~ ^[1-9][0-9]?$ ]] || fail "--valid-days must be 1-99"
    [[ -z "$DELEGATION" || -f "$DELEGATION" ]] || fail "Delegation not found: $DELEGATION"
    [[ -z "$ROOT_PUB" || -f "$ROOT_PUB" ]] || fail "Root public key not found: $ROOT_PUB"
    command -v python3 >/dev/null || fail "python3 required for signing"
    [[ -f "$SCRIPT_DIR/sign-release.py" ]] || fail "sign-release.py not found"
fi

# Validate architectures
for arch in "${ARCHES[@]}"; do
    [[ "$arch" != "x86_64" && "$arch" != "arm64" ]] && fail "Invalid architecture: $arch"
done

# Check for required scripts
[[ ! -x "$SCRIPT_DIR/build-usb-image.sh" ]] && fail "build-usb-image.sh not found or not executable"
if [[ "$BUILD_QCOW2" == "true" ]]; then
    [[ ! -x "$SCRIPT_DIR/build-qcow2.sh" ]] && fail "build-qcow2.sh not found or not executable"
fi

#------------------------------------------------------------------------------
# Helper Functions
#------------------------------------------------------------------------------

# Print section header
section() {
    echo ""
    echo "=============================================================================="
    echo "  $1"
    echo "=============================================================================="
    echo ""
}

# Check if file exists (for skip logic)
check_skip() {
    local file=$1
    if [[ "$SKIP_EXISTING" == "true" && -f "$file" ]]; then
        warn "Skipping: $(basename "$file") already exists"
        return 0
    fi
    return 1
}

# Build USB image for architecture
build_usb() {
    local arch=$1
    local output="${RELEASE_DIR}/phase-boot-${VERSION}-${arch}.img"

    info "Building USB image for $arch..."
    TOTAL_BUILDS=$((TOTAL_BUILDS + 1))

    # Check if should skip
    if check_skip "$output"; then
        SUCCESSFUL_BUILDS=$((SUCCESSFUL_BUILDS + 1))
        return 0
    fi

    # Run build
    if "$SCRIPT_DIR/build-usb-image.sh" \
        --arch "$arch" \
        --output "$output" \
        --size "$IMAGE_SIZE"; then
        ok "USB image built: $(basename "$output")"
        SUCCESSFUL_BUILDS=$((SUCCESSFUL_BUILDS + 1))
        return 0
    else
        fail "USB image build failed for $arch"
        FAILED_BUILDS=$((FAILED_BUILDS + 1))
        return 1
    fi
}

# Build QCOW2 image from USB image
build_qcow2() {
    local arch=$1
    local input="${RELEASE_DIR}/phase-boot-${VERSION}-${arch}.img"
    local output="${RELEASE_DIR}/phase-boot-${VERSION}-${arch}.qcow2"

    info "Building QCOW2 image for $arch..."
    TOTAL_BUILDS=$((TOTAL_BUILDS + 1))

    # Check if input exists
    if [[ ! -f "$input" ]]; then
        warn "Skipping QCOW2: USB image not found: $(basename "$input")"
        FAILED_BUILDS=$((FAILED_BUILDS + 1))
        return 1
    fi

    # Check if should skip
    if check_skip "$output"; then
        SUCCESSFUL_BUILDS=$((SUCCESSFUL_BUILDS + 1))
        return 0
    fi

    # Run build
    if "$SCRIPT_DIR/build-qcow2.sh" \
        --input "$input" \
        --output "$output"; then
        ok "QCOW2 image built: $(basename "$output")"
        SUCCESSFUL_BUILDS=$((SUCCESSFUL_BUILDS + 1))
        return 0
    else
        fail "QCOW2 build failed for $arch"
        FAILED_BUILDS=$((FAILED_BUILDS + 1))
        return 1
    fi
}

#------------------------------------------------------------------------------
# Verified Internet Boot Signing
#------------------------------------------------------------------------------

# Directory holding the signed-target kernel/initramfs for an architecture.
target_source() {
    local arch=$1 dir
    if [[ -n "$TARGETS_DIR" ]]; then
        dir="$TARGETS_DIR/$CHANNEL/$arch"
    elif [[ -f "${BOOT_DIR}/build/${arch}-usb/provider/${CHANNEL}/${arch}/kernel" ]]; then
        dir="${BOOT_DIR}/build/${arch}-usb/provider/${CHANNEL}/${arch}"
    else
        dir="${BOOT_DIR}/build/${arch}/provider/${CHANNEL}/${arch}"
    fi
    [[ -s "$dir/kernel" && -s "$dir/initramfs" ]] || return 1
    echo "$dir"
}

# Rootless Internet USB image to publish for an architecture, if any.
usb_source() {
    local arch=$1 image
    if [[ -n "$USB_IMAGE_DIR" ]]; then
        image="$USB_IMAGE_DIR/phase-boot-${arch}-usb.img"
    else
        image="${BOOT_DIR}/build/${arch}-usb/internet/phase-boot-${arch}-usb.img"
    fi
    [[ -s "$image" ]] && echo "$image"
    return 0
}

# Stage CHANNEL/ARCH trees and sign boot.json, dht-record.json and the USB
# image digest with the delegated release key. One SIGN_EPOCH for all arches.
sign_release() {
    section "Signing Verified Internet Boot Artifacts"
    export SIGN_EPOCH="${SIGN_EPOCH:-$(date -u +%s)}"
    local arch src stage usb name
    local args=()
    for arch in "${ARCHES[@]}"; do
        src=$(target_source "$arch") ||
            fail "No kernel/initramfs for $arch under ${TARGETS_DIR:-build/}; build the target or pass --targets-dir"
        stage="${RELEASE_DIR}/${CHANNEL}/${arch}"
        rm -rf "$stage"
        mkdir -p "$stage"
        for name in kernel initramfs rootfs; do
            if [[ -f "$src/$name" ]]; then cp "$src/$name" "$stage/$name"; fi
        done
        usb=$(usb_source "$arch")
        if [[ -n "$USB_IMAGE_DIR" && -z "$usb" ]]; then
            fail "Missing $USB_IMAGE_DIR/phase-boot-${arch}-usb.img"
        fi
        if [[ -n "$usb" ]]; then
            info "Publishing USB image: $usb"
            cp "$usb" "$stage/phase-boot-${arch}-usb.img"
        fi
        args=(sign-manifest --signing-key "$SIGNING_KEY" --artifacts-dir "$stage"
              --arch "$arch" --channel "$CHANNEL" --generation "$GENERATION" --valid-days "$VALID_DAYS")
        for name in "${MIRRORS[@]}"; do args+=(--mirror "$name"); done
        if [[ -n "$DELEGATION" ]]; then args+=(--delegation "$DELEGATION"); fi
        if [[ -n "$ROOT_PUB" ]]; then args+=(--root-pub "$ROOT_PUB"); fi
        python3 "$SCRIPT_DIR/sign-release.py" "${args[@]}" || fail "Signing failed for $arch"
        if [[ -n "$ROOT_PUB" ]]; then
            python3 "$SCRIPT_DIR/sign-release.py" verify --artifacts-dir "$stage" --root-pub "$ROOT_PUB" ||
                fail "Signed tree for $arch does not verify against $ROOT_PUB"
        fi
        ok "Signed ${CHANNEL}/${arch} generation ${GENERATION}"
        SIGNED_ARCHES+=("$arch")
    done
    echo ""
    info "Publish to each boot mirror (setup-cloud-relay.sh --enable-boot-mirror):"
    echo "  rsync -a --delete ${RELEASE_DIR}/${CHANNEL}/ <mirror>:/var/lib/phase-boot/artifacts/${CHANNEL}/"
}

#------------------------------------------------------------------------------
# Generate Combined Checksums
#------------------------------------------------------------------------------

generate_checksums() {
    section "Generating Combined Checksums"

    local checksum_file="${RELEASE_DIR}/SHA256SUMS"

    info "Generating SHA256SUMS..."

    # Remove old checksums file
    rm -f "$checksum_file"

    # Generate checksums for all files
    cd "$RELEASE_DIR"

    # Find all image files (not individual .sha256 files)
    local files=()
    for arch in "${ARCHES[@]}"; do
        [[ -f "phase-boot-${VERSION}-${arch}.img" ]] && files+=("phase-boot-${VERSION}-${arch}.img")
        [[ -f "phase-boot-${VERSION}-${arch}.qcow2" ]] && files+=("phase-boot-${VERSION}-${arch}.qcow2")
    done
    local signed signed_file
    for signed in ${SIGNED_ARCHES[@]+"${SIGNED_ARCHES[@]}"}; do
        for signed_file in "${CHANNEL}/${signed}"/*; do
            if [[ -f "$signed_file" ]]; then files+=("$signed_file"); fi
        done
    done

    if [[ ${#files[@]} -eq 0 ]]; then
        warn "No image files found for checksum generation"
        cd - >/dev/null
        return 1
    fi

    # Generate combined checksums
    sha256sum "${files[@]}" > "$checksum_file"

    cd - >/dev/null

    ok "SHA256SUMS generated"
    echo ""
    cat "$checksum_file" | sed 's/^/  /'
}

#------------------------------------------------------------------------------
# Generate Release Notes Template
#------------------------------------------------------------------------------

generate_release_notes() {
    section "Generating Release Notes"

    local notes_file="${RELEASE_DIR}/RELEASE_NOTES.md"

    info "Creating release notes template..."

    cat > "$notes_file" <<EOF
# Phase Boot ${VERSION} Release Notes

**Release Date:** $(date +"%Y-%m-%d")

## Overview

[Briefly describe this release - what milestone, major features, or changes]

## What's New

### Features
- [Feature 1]
- [Feature 2]
- [Feature 3]

### Improvements
- [Improvement 1]
- [Improvement 2]

### Bug Fixes
- [Fix 1]
- [Fix 2]

## Download

### x86_64 (Intel/AMD)
EOF

    # Add download links for x86_64 if built
    if [[ " ${ARCHES[*]} " == *" x86_64 "* ]]; then
        cat >> "$notes_file" <<EOF

**USB Image:** \`phase-boot-${VERSION}-x86_64.img\`
- Size: $(du -h "${RELEASE_DIR}/phase-boot-${VERSION}-x86_64.img" 2>/dev/null | cut -f1 || echo "N/A")
- SHA256: \`$(grep "phase-boot-${VERSION}-x86_64.img$" "${RELEASE_DIR}/SHA256SUMS" 2>/dev/null | cut -d' ' -f1 || echo "N/A")\`

EOF
        if [[ "$BUILD_QCOW2" == "true" && -f "${RELEASE_DIR}/phase-boot-${VERSION}-x86_64.qcow2" ]]; then
            cat >> "$notes_file" <<EOF
**QCOW2 Image:** \`phase-boot-${VERSION}-x86_64.qcow2\`
- Size: $(du -h "${RELEASE_DIR}/phase-boot-${VERSION}-x86_64.qcow2" 2>/dev/null | cut -f1 || echo "N/A")
- SHA256: \`$(grep "phase-boot-${VERSION}-x86_64.qcow2$" "${RELEASE_DIR}/SHA256SUMS" 2>/dev/null | cut -d' ' -f1 || echo "N/A")\`

EOF
        fi
    fi

    # Add download links for arm64 if built
    if [[ " ${ARCHES[*]} " == *" arm64 "* ]]; then
        cat >> "$notes_file" <<EOF
### arm64 (ARM 64-bit)

**USB Image:** \`phase-boot-${VERSION}-arm64.img\`
- Size: $(du -h "${RELEASE_DIR}/phase-boot-${VERSION}-arm64.img" 2>/dev/null | cut -f1 || echo "N/A")
- SHA256: \`$(grep "phase-boot-${VERSION}-arm64.img$" "${RELEASE_DIR}/SHA256SUMS" 2>/dev/null | cut -d' ' -f1 || echo "N/A")\`

EOF
        if [[ "$BUILD_QCOW2" == "true" && -f "${RELEASE_DIR}/phase-boot-${VERSION}-arm64.qcow2" ]]; then
            cat >> "$notes_file" <<EOF
**QCOW2 Image:** \`phase-boot-${VERSION}-arm64.qcow2\`
- Size: $(du -h "${RELEASE_DIR}/phase-boot-${VERSION}-arm64.qcow2" 2>/dev/null | cut -f1 || echo "N/A")
- SHA256: \`$(grep "phase-boot-${VERSION}-arm64.qcow2$" "${RELEASE_DIR}/SHA256SUMS" 2>/dev/null | cut -d' ' -f1 || echo "N/A")\`

EOF
        fi
    fi

    if [[ ${#SIGNED_ARCHES[@]} -gt 0 ]]; then
        cat >> "$notes_file" <<EOF
## Verified Internet Boot

- **Channel:** ${CHANNEL} · **Generation (manifest_version):** ${GENERATION}
- **Signing key:** \`$(python3 -c 'import json, sys; print(json.load(open(sys.argv[1]))["signatures"][0]["keyid"])' "${RELEASE_DIR}/${CHANNEL}/${SIGNED_ARCHES[0]}/boot.json")\`
- **Mirrors:** ${MIRRORS[*]}
- **Architectures:** ${SIGNED_ARCHES[*]}

Each \`${CHANNEL}/ARCH/\` tree carries a signed \`boot.json\`, \`dht-record.json\`,
\`delegation.json\` and, when published, \`phase-boot-ARCH-usb.img\` with \`.sha256\`
and an Ed25519 \`.sig\`. Check a tree offline:

\`\`\`bash
python3 boot/scripts/sign-release.py verify --artifacts-dir ${CHANNEL}/x86_64 --root-pub root.pub
\`\`\`

EOF
    fi

    cat >> "$notes_file" <<EOF
## Installation

### Writing to USB Drive

\`\`\`bash
# Linux/macOS
sudo dd if=phase-boot-${VERSION}-ARCH.img of=/dev/sdX bs=4M status=progress
sync

# Windows (use Rufus or similar tool in DD mode)
\`\`\`

### Testing in QEMU

\`\`\`bash
# x86_64
qemu-system-x86_64 -enable-kvm -m 2G \\
  -bios /usr/share/ovmf/OVMF.fd \\
  -drive file=phase-boot-${VERSION}-x86_64.qcow2,format=qcow2,if=virtio

# arm64
qemu-system-aarch64 -M virt -cpu cortex-a57 -m 2G \\
  -bios /usr/share/qemu-efi-aarch64/QEMU_EFI.fd \\
  -drive file=phase-boot-${VERSION}-arm64.qcow2,format=qcow2,if=virtio
\`\`\`

## Known Issues

- [Issue 1]
- [Issue 2]

## Verification

Verify image integrity:

\`\`\`bash
sha256sum -c SHA256SUMS
\`\`\`

## Build Information

- **Build Date:** $(date -u +"%Y-%m-%d %H:%M:%S UTC")
- **Architectures:** ${ARCHES[*]}
- **Image Size:** ${IMAGE_SIZE}

## Previous Releases

- [Link to previous release notes]

---

**Full Changelog:** [link to detailed changelog]
EOF

    ok "Release notes template created: $(basename "$notes_file")"
}

#------------------------------------------------------------------------------
# Print Build Summary
#------------------------------------------------------------------------------

print_summary() {
    section "Build Summary"

    echo "Version:      $VERSION"
    echo "Architectures: ${ARCHES[*]}"
    echo "Output:       $RELEASE_DIR"
    echo ""
    echo "Build Results:"
    echo "  Total:      $TOTAL_BUILDS"
    echo "  Successful: $SUCCESSFUL_BUILDS"
    echo "  Failed:     $FAILED_BUILDS"
    echo ""

    if [[ $FAILED_BUILDS -eq 0 ]]; then
        ok "All builds completed successfully!"
    else
        warn "$FAILED_BUILDS build(s) failed"
    fi

    echo ""
    info "Release artifacts:"
    ls -lh "$RELEASE_DIR" | tail -n +2 | awk '{printf "  %s  %s\n", $5, $9}'
}

#------------------------------------------------------------------------------
# Main Build Process
#------------------------------------------------------------------------------

main() {
    section "Phase Boot Release Builder"

    echo "Version:       $VERSION"
    echo "Architectures: ${ARCHES[*]}"
    echo "Output:        $RELEASE_DIR"
    echo "USB Images:    $BUILD_USB"
    echo "QCOW2 Images:  $BUILD_QCOW2"
    if [[ -n "$SIGNING_KEY" ]]; then
        echo "Signing:       ${CHANNEL} generation ${GENERATION} via ${#MIRRORS[@]} mirror(s)"
    fi
    echo "Image Size:    $IMAGE_SIZE"
    echo ""

    # Create release directory
    mkdir -p "$RELEASE_DIR"
    ok "Release directory: $RELEASE_DIR"

    # Build for each architecture
    for arch in "${ARCHES[@]}"; do
        section "Building for $arch"

        # Build USB image
        if [[ "$BUILD_USB" == "true" ]]; then
            build_usb "$arch" || true
            echo ""
        fi

        # Build QCOW2 image
        if [[ "$BUILD_QCOW2" == "true" ]]; then
            build_qcow2 "$arch" || true
            echo ""
        fi
    done

    # Sign Verified Internet Boot artifacts
    if [[ -n "$SIGNING_KEY" ]]; then
        sign_release
    fi

    # Generate combined checksums
    generate_checksums

    # Generate release notes template
    echo ""
    generate_release_notes

    # Print summary
    echo ""
    print_summary

    # Exit with error if any builds failed
    [[ $FAILED_BUILDS -gt 0 ]] && exit 1
    exit 0
}

#------------------------------------------------------------------------------
# Execute
#------------------------------------------------------------------------------

main
