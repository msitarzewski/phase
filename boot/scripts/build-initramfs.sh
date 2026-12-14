#!/bin/bash
#
# Phase Boot - Initramfs Builder
# Creates compressed CPIO initramfs archives
#

set -euo pipefail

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
INITRAMFS_SRC="${BOOT_DIR}/initramfs"

ARCH="x86_64"
OUTPUT=""
INSTALL_BUSYBOX=true

#------------------------------------------------------------------------------
# Usage
#------------------------------------------------------------------------------

usage() {
    cat <<EOF
Phase Boot - Initramfs Builder

Usage: $(basename "$0") [OPTIONS]

Options:
    -a, --arch ARCH       Target architecture (x86_64, arm64) [default: x86_64]
    -o, --output PATH     Output file path [required]
    -s, --source DIR      Source initramfs directory [default: ../initramfs]
    --no-busybox          Skip busybox symlink installation
    -h, --help            Show this help message

Example:
    $(basename "$0") --arch x86_64 --output build/initramfs-x86_64.img
EOF
    exit 0
}

#------------------------------------------------------------------------------
# Parse Arguments
#------------------------------------------------------------------------------

while [[ $# -gt 0 ]]; do
    case $1 in
        -a|--arch)     ARCH="$2"; shift 2 ;;
        -o|--output)   OUTPUT="$2"; shift 2 ;;
        -s|--source)   INITRAMFS_SRC="$2"; shift 2 ;;
        --no-busybox)  INSTALL_BUSYBOX=false; shift ;;
        -h|--help)     usage ;;
        *)             fail "Unknown option: $1" ;;
    esac
done

# Validate required arguments
[[ -z "$OUTPUT" ]] && fail "Output path required. Use --output PATH"
[[ ! -d "$INITRAMFS_SRC" ]] && fail "Initramfs source not found: $INITRAMFS_SRC"

#------------------------------------------------------------------------------
# Install BusyBox Symlinks
#------------------------------------------------------------------------------

install_busybox_symlinks() {
    local bin_dir="$1"

    info "Installing BusyBox symlinks..."

    # Common busybox applets needed for boot
    local applets=(
        # Shell
        sh ash uname date touch mktemp find insmod modprobe dmesg
        # Core utils
        ls cat echo cp mv rm mkdir rmdir ln pwd basename dirname
        # File operations
        head tail wc grep sed awk cut sort uniq tr
        # System
        mount umount losetup sync chmod chown mknod switch_root stat mountpoint
        # Process
        ps kill pkill sleep
        # Network
        ip ping route ifconfig hostname
        # Compression
        gzip gunzip zcat
        # Archive
        tar cpio
        # Misc
        true false test '[' env clear reset stty
        # DHCP
        udhcpc
    )

    local count=0
    for applet in "${applets[@]}"; do
        if [[ ! -e "${bin_dir}/${applet}" ]]; then
            ln -sf busybox "${bin_dir}/${applet}"
            count=$((count + 1))
        fi
    done

    ok "Created $count busybox symlinks"
}

#------------------------------------------------------------------------------
# Build Initramfs
#------------------------------------------------------------------------------

build_initramfs() {
    info "Building initramfs for ${ARCH}..."

    # Stage outside the output directory.
    WORK_DIR=$(mktemp -d)
    cleanup_initramfs() {
        rm -rf "${WORK_DIR:-}"
    }
    trap cleanup_initramfs EXIT

    local work_dir="$WORK_DIR"
    info "Work directory: $work_dir"

    # Copy source to work directory
    cp -a "$INITRAMFS_SRC/." "$work_dir/"

    # Ensure init is executable
    if [[ -f "$work_dir/init" ]]; then
        chmod +x "$work_dir/init"
        ok "Init script found and made executable"
    else
        fail "No init script found in $INITRAMFS_SRC"
    fi

    # Create essential directories
    mkdir -p "$work_dir"/{bin,sbin,etc,dev,proc,sys,run,tmp,usr/{bin,sbin,lib},lib,lib64}

    # Install busybox symlinks if busybox exists
    if [[ "$INSTALL_BUSYBOX" == "true" ]]; then
        # Check for busybox in work dir or try to copy from host
        if [[ -n "${BUSYBOX:-}" ]]; then
            cp "$BUSYBOX" "$work_dir/bin/busybox"
            chmod +x "$work_dir/bin/busybox"
        fi
        if [[ -f "$work_dir/bin/busybox" ]]; then
            install_busybox_symlinks "$work_dir/bin"
        elif command -v busybox &>/dev/null; then
            local host_busybox
            host_busybox=$(command -v busybox)
            if [[ $(file "$host_busybox") == *"statically linked"* ]]; then
                cp "$host_busybox" "$work_dir/bin/busybox"
                chmod +x "$work_dir/bin/busybox"
                install_busybox_symlinks "$work_dir/bin"
            else
                warn "Host busybox is not static, skipping copy"
            fi
        else
            warn "No busybox found, initramfs may not boot properly"
        fi
    fi

    # BSD cpio lacks --reproducible. Write the same Linux newc headers
    # everywhere, including early device nodes without mknod or privileges.
    local epoch=${SOURCE_DATE_EPOCH:-$(git -C "$BOOT_DIR" log -1 --format=%ct 2>/dev/null || echo 0)}
    mkdir -p "$work_dir/etc/phase"
    printf '%s\n' "$epoch" > "$work_dir/etc/phase/not-before"
    python3 - "$work_dir" "$OUTPUT" "$epoch" <<'PYTHON'
import gzip
import os
from pathlib import Path
import shutil
import stat
import sys

root, output = map(Path, sys.argv[1:3])
epoch = int(sys.argv[3])
if not 0 <= epoch <= 0xffffffff:
    sys.exit("SOURCE_DATE_EPOCH outside newc range")

nodes = {"dev/console": (0o600, 5, 1), "dev/null": (0o666, 1, 3),
         "dev/zero": (0o666, 1, 5), "dev/tty": (0o666, 5, 0)}
paths = {p.relative_to(root).as_posix() for p in root.rglob("*")}

def entry(stream, ino, name, mode, size, major=0, minor=0):
    path = os.fsencode(name) + b"\0"
    fields = (ino, mode, 0, 0, 1, epoch, size, 0, 0, major, minor, len(path), 0)
    if size > 0xffffffff:
        sys.exit("File too large for newc: " + name)
    header = b"070701" + b"".join(b"%08x" % value for value in fields)
    stream.write(header + path + bytes(-(len(header) + len(path)) % 4))

with output.open("wb") as out, gzip.GzipFile(filename="", fileobj=out, mode="wb", mtime=0) as archive:
    for ino, name in enumerate(sorted(paths.union(nodes)), 1):
        if name in nodes:
            perm, major, minor = nodes[name]
            entry(archive, ino, name, stat.S_IFCHR | perm, 0, major, minor)
            continue
        path = root / name
        metadata = path.lstat()
        if stat.S_ISDIR(metadata.st_mode):
            entry(archive, ino, name, stat.S_IFDIR | 0o755, 0)
        elif stat.S_ISLNK(metadata.st_mode):
            target = os.fsencode(os.readlink(path))
            entry(archive, ino, name, stat.S_IFLNK | 0o777, len(target))
            archive.write(target + bytes(-len(target) % 4))
        elif stat.S_ISREG(metadata.st_mode):
            perm = 0o755 if metadata.st_mode & 0o111 else 0o644
            entry(archive, ino, name, stat.S_IFREG | perm, metadata.st_size)
            with path.open("rb") as src:
                shutil.copyfileobj(src, archive)
            archive.write(bytes(-metadata.st_size % 4))
        else:
            sys.exit("Unsupported initramfs entry: " + name)
    entry(archive, 0, "TRAILER!!!", 0, 0)
PYTHON

    # Report results
    local size
    size=$(du -h "$OUTPUT" | cut -f1)
    local checksum
    if command -v sha256sum &>/dev/null; then
        checksum=$(sha256sum "$OUTPUT" | cut -d' ' -f1)
    else
        checksum=$(shasum -a 256 "$OUTPUT" | cut -d' ' -f1)
    fi

    echo ""
    ok "Initramfs created successfully!"
    echo ""
    info "Output:   $OUTPUT"
    info "Size:     $size"
    info "Arch:     $ARCH"
    info "SHA256:   ${checksum:0:16}..."
}

#------------------------------------------------------------------------------
# Main
#------------------------------------------------------------------------------

echo "Phase Boot - Initramfs Builder"
echo "==============================="
echo ""

# Ensure output directory exists
mkdir -p "$(dirname "$OUTPUT")"

# Build
build_initramfs

echo ""
ok "Done!"
