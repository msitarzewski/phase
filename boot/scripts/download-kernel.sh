#!/bin/bash
# download-kernel.sh - Pinned Debian VM inputs or historical Alpine USB kernel
# Part of Phase Boot - minimal bootloader system

set -e

# Colors for output
RED='\033[0;31m'
GREEN='\033[0;32m'
YELLOW='\033[1;33m'
BLUE='\033[0;34m'
NC='\033[0m' # No Color

# Default values
ARCH="x86_64"
OUTPUT_DIR="$(dirname "$0")/../build/kernel"
VERSION="edge"
VM=false
USB=false
ALPINE_MIRROR="https://dl-cdn.alpinelinux.org/alpine"

# Parse arguments
while [[ $# -gt 0 ]]; do
    case $1 in
        --vm) VM=true; shift ;;
        --usb) USB=true; shift ;;
        --arch)
            ARCH="$2"
            shift 2
            ;;
        --output)
            OUTPUT_DIR="$2"
            shift 2
            ;;
        --version)
            VERSION="$2"
            shift 2
            ;;
        -h|--help)
            echo "Usage: $0 [OPTIONS]"
            echo ""
            echo "Download pre-built kernels for Phase Boot"
            echo ""
            echo "Options:"
            echo "  --arch ARCH       Architecture: x86_64 or arm64 (default: x86_64)"
            echo "  --output DIR      Output directory (default: ../build/kernel)"
            echo "  --vm              Pinned Debian cloud kernel, BusyBox, VM modules and EFI loader"
            echo "  --usb             Pinned Debian generic kernel + physical NIC/USB-HID/EFI modules (x86_64)"
            echo "                    PHASE_VM_PACKAGES can point to a local directory of .debs"
            echo "  --version VER     Alpine version: edge, v3.19, etc (default: edge)"
            echo "  -h, --help        Show this help message"
            echo ""
            echo "Example:"
            echo "  $0 --arch x86_64 --output ./kernel"
            exit 0
            ;;
        *)
            echo -e "${RED}Error: Unknown option $1${NC}"
            exit 1
            ;;
    esac
done

# Validate architecture
case "$ARCH" in
    x86_64)
        ALPINE_ARCH="x86_64"
        KERNEL_NAME="vmlinuz-x86_64"
        ;;
    arm64)
        ALPINE_ARCH="aarch64"
        KERNEL_NAME="vmlinuz-arm64"
        ;;
    *)
        echo -e "${RED}Error: Unsupported architecture: $ARCH${NC}"
        echo "Supported: x86_64, arm64"
        exit 1
        ;;
esac

# The VM and USB profiles are independent of the old Alpine downloader below.
# Hashes are from the authenticated Debian trixie and trixie-security package indexes.
if [[ "$VM" == true || "$USB" == true ]]; then
    set -eu
    if [[ "$USB" == true && "$ARCH" != "x86_64" ]]; then
        echo "Error: --usb bare-metal profile currently supports ARCH=x86_64 only" >&2
        exit 2
    fi
    case "$ARCH" in
        x86_64)
            deb_arch=amd64
            efi=x64
            if [[ "$USB" == true ]]; then
                kernel_sha=6f8cdb223dd977ec59e38f39e35bd852cc1195c007e4f78e02f2c5bdb2ee788b
            else
                kernel_sha=1f4a33ce7871990e4a02c01a2e2673e8d59168c49ef3769ee8c2bff6c47df3f6
            fi
            busybox_sha=598a3fd92bdafc34cd81196b2952ad36e910e47a4ecf162f8ce5e8e262598e53
            efi_sha=390ecdcef9bbb753f51bb6d8f696bdae2f1dbedde7239c49ccb2512f137a8933
            ;;
        arm64)
            deb_arch=arm64
            efi=aa64
            kernel_sha=92c28ac25398021a3b20cf61b0dd04ccfde42d0987e5a0026608ffe4245495fb
            busybox_sha=c833be48abfa16bc19c4966ec93e289ff1ce5d2f1476cad3a57bd105378cd15c
            efi_sha=0e4529d9a72b35c31f34151ef8a0df20f322cfef679f4f5439394e60505b91a2
            ;;
    esac
    mkdir -p "$OUTPUT_DIR"
    stage=$(mktemp -d "$OUTPUT_DIR/.vm.XXXXXXXX")
    trap 'rm -rf "$stage"' EXIT
    vm_package() {
        local path=$1 expected=$2 pkg
        pkg=${path##*/}
        if [[ -n ${PHASE_VM_PACKAGES:-} && ( -f "$PHASE_VM_PACKAGES/$pkg" || ( $pkg == busybox-static_* && -f "$PHASE_VM_PACKAGES/${pkg/busybox-static_/busybox-static_1%3a}" ) ) ]]; then
            # apt-get download includes the encoded epoch on busybox packages.
            if [[ ! -f "$PHASE_VM_PACKAGES/$pkg" && $pkg == busybox-static_* ]]; then
                pkg=${pkg/busybox-static_/busybox-static_1%3a}
            fi
            cp "$PHASE_VM_PACKAGES/$pkg" "$stage/package.deb"
        else
            curl -fsSL --proto '=https' --proto-redir '=https' \
                "https://snapshot.debian.org/archive/${path%%/*}/20261212T200000Z/${path#*/}" \
                -o "$stage/package.deb"
        fi
        (
            cd "$stage"
            if command -v sha256sum >/dev/null; then
                printf '%s  package.deb\n' "$expected" | sha256sum -c -
            else
                printf '%s  package.deb\n' "$expected" | shasum -a 256 -c -
            fi
        )
        ar -p "$stage/package.deb" data.tar.xz > "$stage/data.tar.xz"
    }

    if [[ "$USB" == true ]]; then
        kernel="6.12.121+deb13-$deb_arch"
    else
        kernel="6.12.121+deb13-cloud-$deb_arch"
    fi
    vm_package "debian-security/pool/updates/main/l/linux-signed-$deb_arch/linux-image-${kernel}_6.12.121-1_${deb_arch}.deb" "$kernel_sha"
    drivers="./usr/lib/modules/$kernel/kernel"
    if [[ "$USB" == true ]]; then
        tar -xJf "$stage/data.tar.xz" -C "$stage" "./boot/vmlinuz-$kernel" "./boot/config-$kernel" "./usr/lib/modules/$kernel/kernel"
        for config in PACKET VIRTIO VIRTIO_PCI KEXEC SQUASHFS_XZ FB_EFI; do
            grep -qx "CONFIG_${config}=y" "$stage/boot/config-$kernel" ||
                { echo "Missing built-in CONFIG_$config" >&2; exit 1; }
        done
        mv "$stage/boot/vmlinuz-$kernel" "$stage/$KERNEL_NAME"
        cp "$stage/$drivers/drivers/block/virtio_blk.ko.xz" "$stage/virtio_blk.ko.xz"
        mkdir -p "$stage/modules/$kernel"
        python3 - "$stage/usr/lib/modules/$kernel/kernel" "$stage/modules/$kernel" <<'PYTHON'
import lzma, pathlib, re, sys
src = pathlib.Path(sys.argv[1])
dst = pathlib.Path(sys.argv[2])
wanted = [
    "virtio_blk", "virtio_net", "loop", "squashfs", "overlay",
    "e1000e", "e1000", "igb", "igc", "ixgbe", "ixgbevf",
    "realtek", "r8169", "tg3", "atlantic",
    "thunderbolt", "typec", "typec_ucsi", "ucsi_acpi",
    "usbnet", "r8152", "r8153_ecm", "ax88179_178a", "asix", "aqc111",
    "cdc_ether", "cdc_ncm",
    "rfkill", "aes_generic", "ccm", "ctr", "gcm", "cmac", "michael_mic",
    "rtw89_8852be", "rtw89_8852ae", "rtw89_8852ce", "rtw89_8851be",
    "rtw88_8822ce", "rtw88_8821ce", "rtw88_8822be",
    "iwlwifi", "iwlmvm", "iwldvm",
    "mt7921e", "mt7925e",
    "ath10k_pci", "ath11k_pci",
    "xhci_pci", "ehci_pci", "usbhid", "hid_generic",
]
def norm(n): return n.replace("-", "_")
by_name = {norm(p.name[:-6]): p for p in src.rglob("*.ko.xz")}
resolved, order, visiting = {}, [], set()
def resolve(name):
    name = norm(name)
    if name in resolved or name in visiting:
        return
    p = by_name.get(name)
    if not p:
        return
    visiting.add(name)
    ko = lzma.decompress(p.read_bytes())
    m = re.search(rb"\x00depends=([^\x00]*)\x00", ko)
    deps = [norm(d) for d in m.group(1).decode().split(",") if d] if m else []
    for d in deps:
        resolve(d)
    resolved[name] = ko
    order.append(name)
for w in wanted:
    resolve(w)
for name in order:
    (dst / f"{name}.ko").write_bytes(resolved[name])
(dst / "load.order").write_text("\n".join(order) + "\n")
print(f"Resolved {len(order)} bare-metal + VirtIO modules ({sum(len(v) for v in resolved.values()) / 1048576:.2f} MiB)")
PYTHON
        # Extract compact pinned Wi-Fi firmware blobs (Realtek rtw89/rtw88, MediaTek MT792x, Intel AX/BE)
        # using Python tarfile so extraction works identically on macOS BSD tar and Linux GNU tar.
        mkdir -p "$stage/firmware"
        extract_fw() {
            local deb_path=$1 deb_sha=$2 prefixes=$3
            vm_package "$deb_path" "$deb_sha"
            python3 - "$stage/data.tar.xz" "$stage/firmware" "$prefixes" <<'PYFW'
import os, pathlib, sys, tarfile
tar_path, out_dir, prefixes = sys.argv[1], pathlib.Path(sys.argv[2]), sys.argv[3].split(",")
with tarfile.open(tar_path, "r:xz") as tf:
    for m in tf.getmembers():
        norm = m.name.lstrip("./")
        if not norm.startswith("usr/lib/firmware/"):
            continue
        rel = norm[len("usr/lib/firmware/"):]
        if not any(rel.startswith(p) for p in prefixes):
            continue
        if ".." in pathlib.PurePosixPath(rel).parts:
            continue
        target = out_dir / rel
        if m.isdir():
            target.mkdir(parents=True, exist_ok=True)
        elif m.isfile():
            target.parent.mkdir(parents=True, exist_ok=True)
            with tf.extractfile(m) as src:
                if src is not None:
                    target.write_bytes(src.read())
        elif m.issym():
            target.parent.mkdir(parents=True, exist_ok=True)
            if target.exists() or target.is_symlink():
                target.unlink()
            os.symlink(m.linkname, target)
PYFW
        }
        extract_fw "debian/pool/non-free-firmware/f/firmware-nonfree/firmware-realtek_20250410-2_all.deb" \
            "925755a9b0891c7dc39bbb73d28ab8f7193d37303b5022e8bc9d458b9b4aaa4e" \
            "rtw89/,rtw88/"
        extract_fw "debian/pool/non-free-firmware/f/firmware-nonfree/firmware-mediatek_20250410-2_all.deb" \
            "957f82d72d413f4577f45bfad03237b1dd6f8693eddc226ac452f9c5d4187012" \
            "mediatek/WIFI_MT792,mediatek/WIFI_RAM_CODE_MT792,mediatek/WIFI_RAM_CODE_MT7961,mediatek/WIFI_MT7961,mediatek/mt7925/"
        extract_fw "debian/pool/non-free-firmware/f/firmware-nonfree/firmware-iwlwifi_20250410-2_all.deb" \
            "ec0e18c0214abb1402b244c41e8f6769ffb3f4d75486536c007c5bef95f08cf5" \
            "iwlwifi-cc-a0-,iwlwifi-QuZ-a0-hr-b0-,iwlwifi-ty-a0-gf-a0-,iwlwifi-so-a0-gf-a0-,iwlwifi-so-a0-hr-b0-,iwlwifi-ma-b0-gf-a0-"
        fw_mib=$(du -sm "$stage/firmware" | awk '{print $1}')
        echo "Staged pinned Wi-Fi firmware (${fw_mib} MiB)"
    else
        # Extract only the drivers for this exact ABI. PCI transport (including
        # modern/legacy helpers) and AF_PACKET are built into both cloud kernels.
        tar -xJf "$stage/data.tar.xz" -C "$stage" "./boot/vmlinuz-$kernel" "./boot/config-$kernel" \
            "$drivers/drivers/block/virtio_blk.ko.xz" "$drivers/drivers/block/loop.ko.xz" \
            "$drivers/net/core/failover.ko.xz" "$drivers/drivers/net/net_failover.ko.xz" \
            "$drivers/drivers/net/virtio_net.ko.xz" "$drivers/fs/squashfs/squashfs.ko.xz" \
            "$drivers/fs/overlayfs/overlay.ko.xz"
        for config in PACKET VIRTIO VIRTIO_PCI VIRTIO_PCI_LIB VIRTIO_PCI_LIB_LEGACY KEXEC SQUASHFS_XZ; do
            grep -qx "CONFIG_${config}=y" "$stage/boot/config-$kernel" ||
                { echo "Missing built-in CONFIG_$config" >&2; exit 1; }
        done
        mv "$stage/boot/vmlinuz-$kernel" "$stage/$KERNEL_NAME"
        cp "$stage/$drivers/drivers/block/virtio_blk.ko.xz" "$stage/virtio_blk.ko.xz"
        mkdir -p "$stage/modules/$kernel"
        for module in "$stage/$drivers"/*/*/*.ko.xz; do
            name=${module##*/}
            xz -dc "$module" > "$stage/modules/$kernel/${name%.xz}"
        done
    fi
    vm_package "debian/pool/main/b/busybox/busybox-static_1.37.0-6+b9_${deb_arch}.deb" "$busybox_sha"
    tar -xJOf "$stage/data.tar.xz" ./usr/bin/busybox > "$stage/busybox"
    chmod +x "$stage/busybox"
    vm_package "debian/pool/main/s/systemd/systemd-boot-efi_257.13-1~deb13u1_${deb_arch}.deb" "$efi_sha"
    tar -xJOf "$stage/data.tar.xz" "./usr/lib/systemd/boot/efi/systemd-boot$efi.efi" > "$stage/loader.efi"
    rm -rf "$OUTPUT_DIR/modules" "$OUTPUT_DIR/firmware"
    mkdir -p "$OUTPUT_DIR/modules/$kernel"
    cp "$stage/modules/$kernel/"* "$OUTPUT_DIR/modules/$kernel/"
    if [[ -d "$stage/firmware" ]] && [[ -n "$(ls -A "$stage/firmware" 2>/dev/null)" ]]; then
        cp -a "$stage/firmware" "$OUTPUT_DIR/firmware"
    fi
    mv "$stage/$KERNEL_NAME" "$stage/virtio_blk.ko.xz" "$stage/busybox" "$stage/loader.efi" "$OUTPUT_DIR/"
    echo "Verified $kernel inputs in $OUTPUT_DIR"
    exit 0
fi

echo -e "${BLUE}Phase Boot Kernel Downloader${NC}"
echo -e "${BLUE}============================${NC}"
echo ""
echo "Architecture: $ARCH ($ALPINE_ARCH)"
echo "Version:      $VERSION"
echo "Output:       $OUTPUT_DIR"
echo ""

# Create output directory
mkdir -p "$OUTPUT_DIR"
cd "$OUTPUT_DIR"

# Determine the release URL
RELEASES_URL="${ALPINE_MIRROR}/${VERSION}/releases/${ALPINE_ARCH}"
echo -e "${BLUE}Fetching release information...${NC}"

# Get the latest release file list
RELEASE_INDEX=$(curl -sL "$RELEASES_URL/latest-releases.yaml" 2>/dev/null || true)

if [ -z "$RELEASE_INDEX" ]; then
    echo -e "${YELLOW}Warning: Could not fetch latest-releases.yaml, using fallback method${NC}"
    # Fallback: try to get directory listing
    RELEASE_LIST=$(curl -sL "$RELEASES_URL/" | grep -oP 'alpine-minirootfs-[0-9.]+-'"$ALPINE_ARCH"'\.tar\.gz' | head -1)
    if [ -z "$RELEASE_LIST" ]; then
        echo -e "${RED}Error: Could not determine latest release${NC}"
        exit 1
    fi
    MINIROOTFS_FILE="$RELEASE_LIST"
else
    # Parse YAML to get minirootfs file
    MINIROOTFS_FILE=$(echo "$RELEASE_INDEX" | grep -A5 "flavor: alpine-minirootfs" | grep "file:" | head -1 | awk '{print $2}')
    if [ -z "$MINIROOTFS_FILE" ]; then
        echo -e "${RED}Error: Could not parse release information${NC}"
        exit 1
    fi
fi

echo "Release file: $MINIROOTFS_FILE"

# Download minirootfs to extract kernel
MINIROOTFS_URL="${RELEASES_URL}/${MINIROOTFS_FILE}"
CHECKSUM_URL="${RELEASES_URL}/${MINIROOTFS_FILE}.sha256"

echo ""
echo -e "${BLUE}Downloading checksums...${NC}"
if ! curl -fL -o "${MINIROOTFS_FILE}.sha256" "$CHECKSUM_URL" 2>/dev/null; then
    echo -e "${YELLOW}Warning: Could not download checksum file${NC}"
    SKIP_CHECKSUM=1
else
    echo -e "${GREEN}✓ Checksums downloaded${NC}"
    SKIP_CHECKSUM=0
fi

# Download the minirootfs
echo ""
echo -e "${BLUE}Downloading Alpine minirootfs...${NC}"
if [ -f "$MINIROOTFS_FILE" ]; then
    echo -e "${YELLOW}File already exists, skipping download${NC}"
else
    if ! curl -fL --progress-bar -o "$MINIROOTFS_FILE" "$MINIROOTFS_URL"; then
        echo -e "${RED}Error: Failed to download $MINIROOTFS_FILE${NC}"
        exit 1
    fi
    echo -e "${GREEN}✓ Download complete${NC}"
fi

# Verify checksum
if [ $SKIP_CHECKSUM -eq 0 ]; then
    echo ""
    echo -e "${BLUE}Verifying checksum...${NC}"
    if sha256sum -c "${MINIROOTFS_FILE}.sha256" 2>/dev/null | grep -q OK; then
        echo -e "${GREEN}✓ Checksum verified${NC}"
    else
        echo -e "${RED}Error: Checksum verification failed${NC}"
        exit 1
    fi
fi

# Now we need to get the actual kernel
# Alpine minirootfs doesn't include kernel, we need to download kernel package
echo ""
echo -e "${BLUE}Downloading kernel packages...${NC}"

# Determine package repository
REPO_URL="${ALPINE_MIRROR}/${VERSION}/main/${ALPINE_ARCH}"

# Download APKINDEX to find kernel package
echo "Fetching package index..."
if ! curl -fL -o APKINDEX.tar.gz "${REPO_URL}/APKINDEX.tar.gz" 2>/dev/null; then
    echo -e "${RED}Error: Could not download package index${NC}"
    exit 1
fi

# Extract and find linux-lts package
tar -xzf APKINDEX.tar.gz APKINDEX 2>/dev/null || {
    echo -e "${RED}Error: Could not extract package index${NC}"
    exit 1
}

# Find the linux-lts package name
KERNEL_PKG=$(grep -A20 "^P:linux-lts$" APKINDEX | grep "^V:" | head -1 | cut -d: -f2)

if [ -z "$KERNEL_PKG" ]; then
    echo -e "${RED}Error: Could not find linux-lts package${NC}"
    exit 1
fi

KERNEL_APK="linux-lts-${KERNEL_PKG}.apk"
KERNEL_URL="${REPO_URL}/${KERNEL_APK}"

echo "Kernel package: $KERNEL_APK"
echo ""

# Download kernel package
echo -e "${BLUE}Downloading kernel package...${NC}"
if ! curl -fL --progress-bar -o "$KERNEL_APK" "$KERNEL_URL"; then
    echo -e "${RED}Error: Failed to download kernel package${NC}"
    exit 1
fi
echo -e "${GREEN}✓ Kernel package downloaded${NC}"

# Extract kernel from package
echo ""
echo -e "${BLUE}Extracting kernel...${NC}"

# APK files are tar.gz archives
mkdir -p kernel-extract
cd kernel-extract

if ! tar -xzf "../$KERNEL_APK" 2>/dev/null; then
    echo -e "${RED}Error: Could not extract kernel package${NC}"
    exit 1
fi

# Find vmlinuz file
VMLINUZ_PATH=$(find . -name "vmlinuz-lts" -o -name "vmlinuz*" | head -1)

if [ -z "$VMLINUZ_PATH" ]; then
    echo -e "${RED}Error: Could not find vmlinuz in package${NC}"
    exit 1
fi

# Copy kernel to output directory with standardized name
cp "$VMLINUZ_PATH" "../$KERNEL_NAME"
cd ..

# Clean up
rm -rf kernel-extract
rm -f APKINDEX APKINDEX.tar.gz

echo -e "${GREEN}✓ Kernel extracted: $KERNEL_NAME${NC}"

# Also extract modules if needed
echo ""
echo -e "${BLUE}Downloading kernel modules...${NC}"

# Already downloaded as KERNEL_APK, so we extract modules

mkdir -p modules-extract
cd modules-extract
tar -xzf "../$KERNEL_APK" 2>/dev/null || true

# Copy modules if they exist
if [ -d "lib/modules" ]; then
    mkdir -p ../modules
    cp -R lib/modules/* ../modules/ 2>/dev/null || true
    echo -e "${GREEN}✓ Modules extracted${NC}"
else
    echo -e "${YELLOW}Note: No modules found in package${NC}"
fi

cd ..
rm -rf modules-extract

# Get kernel version
KERNEL_VERSION=$(strings "$KERNEL_NAME" | grep -E "^[0-9]+\.[0-9]+\.[0-9]+" | head -1)
if [ -z "$KERNEL_VERSION" ]; then
    KERNEL_VERSION="unknown"
fi

# Create metadata file
cat > kernel-info.txt <<EOF
Kernel Information
==================
Architecture: $ARCH ($ALPINE_ARCH)
Alpine Version: $VERSION
Kernel File: $KERNEL_NAME
Kernel Version: $KERNEL_VERSION
Package: $KERNEL_APK
Downloaded: $(date -u +"%Y-%m-%d %H:%M:%S UTC")
Source: $KERNEL_URL
EOF

echo ""
echo -e "${GREEN}✓ Kernel download complete!${NC}"
echo ""
echo "Output directory: $(pwd)"
echo "Kernel file: $KERNEL_NAME"
echo "Kernel version: $KERNEL_VERSION"
echo ""

# Display file info
ls -lh "$KERNEL_NAME"
echo ""
echo -e "${BLUE}Files available:${NC}"
ls -lh

# Optional cleanup
echo ""
read -p "Remove temporary files (minirootfs, apk)? [y/N] " -n 1 -r
echo
if [[ $REPLY =~ ^[Yy]$ ]]; then
    rm -f "$MINIROOTFS_FILE" "$MINIROOTFS_FILE.sha256" "$KERNEL_APK"
    echo -e "${GREEN}✓ Temporary files removed${NC}"
fi

echo ""
echo -e "${GREEN}Done! Kernel ready to use.${NC}"
