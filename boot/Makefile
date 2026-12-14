# Phase Boot - Comprehensive Build System
# Build bootable USB images for x86_64 and ARM64 architectures

#------------------------------------------------------------------------------
# Configuration
#------------------------------------------------------------------------------

# Default architecture (can be overridden: make ARCH=arm64)
ARCH ?= x86_64
SOURCE_DATE_EPOCH ?= $(shell git log -1 --format=%ct 2>/dev/null || echo 0)
export SOURCE_DATE_EPOCH
SERIAL = $(if $(filter arm64,$(ARCH)),ttyAMA0,ttyS0)
RUST_TARGET ?= $(if $(filter arm64,$(ARCH)),aarch64,x86_64)-unknown-linux-musl
BUSYBOX ?= $(firstword $(wildcard /bin/busybox /usr/bin/busybox /bin/busybox-static /usr/bin/busybox-static))

# Version and branding
VERSION := 0.1.0-M1
PROJECT := phase-boot
IMAGE_NAME := $(PROJECT)-$(ARCH).img

# Build directories
BUILD_DIR := build
ESP_BUILD := $(BUILD_DIR)/esp
INITRAMFS_BUILD := $(BUILD_DIR)/initramfs
ROOTFS_BUILD := $(BUILD_DIR)/rootfs
CACHE_BUILD := $(BUILD_DIR)/cache
KERNEL_DIR := $(BUILD_DIR)/kernel
SCRIPTS_DIR := scripts

# Source directories
ESP_SRC := esp
INITRAMFS_SRC := initramfs
ROOTFS_SRC := rootfs

# Image configuration (sizes in MB)
IMAGE_SIZE := 4096
ESP_SIZE := 512
CACHE_SIZE := 1024
ROOTFS_SIZE := 512

# Bootloader
SYSTEMD_BOOT_X86 := /usr/lib/systemd/boot/efi/systemd-bootx64.efi
SYSTEMD_BOOT_ARM := /usr/lib/systemd/boot/efi/systemd-bootaa64.efi

# Tools
MKSQUASHFS := mksquashfs
MKFS_FAT := mkfs.vfat
MKFS_EXT4 := mkfs.ext4
SGDISK := sgdisk
DD := dd
QEMU_X86 := qemu-system-x86_64
QEMU_ARM := qemu-system-aarch64

# Colors for output
COLOR_RESET := \033[0m
COLOR_BOLD := \033[1m
COLOR_RED := \033[31m
COLOR_GREEN := \033[32m
COLOR_BLUE := \033[34m
COLOR_YELLOW := \033[33m
COLOR_CYAN := \033[36m

#------------------------------------------------------------------------------
# Phony Targets
#------------------------------------------------------------------------------

.PHONY: all clean help deps \
        esp kernel-x86_64 kernel-arm64 download-kernel initramfs rootfs image \
        vm test-qemu-x86 test-qemu-arm \
        verify dirs

#------------------------------------------------------------------------------
# Default Target
#------------------------------------------------------------------------------

all: dirs esp initramfs rootfs image
	@echo "$(COLOR_GREEN)$(COLOR_BOLD)✓ Build complete: $(BUILD_DIR)/$(IMAGE_NAME)$(COLOR_RESET)"

#------------------------------------------------------------------------------
# Help Target
#------------------------------------------------------------------------------

help:
	@echo "$(COLOR_BOLD)Phase Boot - Build System$(COLOR_RESET)"
	@echo ""
	@echo "$(COLOR_BOLD)Usage:$(COLOR_RESET)"
	@echo "  make [target] [ARCH=x86_64|arm64]"
	@echo ""
	@echo "$(COLOR_BOLD)Main Targets:$(COLOR_RESET)"
	@echo "  $(COLOR_BLUE)all$(COLOR_RESET)              - Build everything (default)"
	@echo "  $(COLOR_BLUE)clean$(COLOR_RESET)            - Remove all build artifacts"
	@echo "  $(COLOR_BLUE)help$(COLOR_RESET)             - Show this help message"
	@echo ""
	@echo "$(COLOR_BOLD)Component Targets:$(COLOR_RESET)"
	@echo "  $(COLOR_BLUE)esp$(COLOR_RESET)              - Build ESP partition contents"
	@echo "  $(COLOR_BLUE)kernel-x86_64$(COLOR_RESET)    - Download/prepare x86_64 kernel"
	@echo "  $(COLOR_BLUE)kernel-arm64$(COLOR_RESET)     - Download/prepare ARM64 kernel"
	@echo "  $(COLOR_BLUE)initramfs$(COLOR_RESET)        - Build initramfs for current ARCH"
	@echo "  $(COLOR_BLUE)rootfs$(COLOR_RESET)           - Build seed SquashFS"
	@echo "  $(COLOR_BLUE)vm$(COLOR_RESET)               - Rootless UEFI seed disk (Private by default)"
	@echo "  $(COLOR_BLUE)image$(COLOR_RESET)            - Assemble full USB image"
	@echo "  lab              - Build pinned Linux seed, Debian 13 target and signed boot.json"
	@echo "  demo1 / demo2    - Boot lab target directly / via local plasmd and kexec"
	@echo "  demo3 / demo3-uefi - Automatic DHT discovery + kexec (direct / EDK2 UEFI)"
	@echo "  usb-lab / burn-usb - Build bare-metal GPT UEFI USB image / burn directly to USB"
	@echo "  usb-internet     - Internet-default verified USB (mirrors + signed UTC; see below)"
	@echo "    PHASE_ROOT_KEY=root.pub PHASE_DELEGATION=delegation.json PHASE_TIME_KEY=time.pub"
	@echo "    PHASE_MIN_GENERATION=N PHASE_MIRRORS='https://...' PHASE_TIME_MIRRORS='https://.../v1/time'"
	@echo "    PHASE_OFFLINE_TARGET=1 (LUCID target in Private Offline). Keys: scripts/sign-release.py"
	@echo "  check-rtc        - Require seed rejection with a pre-2025 RTC"
	@echo "  make lab demo1 demo2 ARCH=x86_64   # or ARCH=arm64"
	@echo "  Lab needs Docker, QEMU, mtools, Python 3, Cargo, ar and xz."
	@echo "  PHASE_VM_PACKAGES optionally points at cached Debian kernel inputs."
	@echo "  Fix SOURCE_DATE_EPOCH and reuse the local lab key for identical bytes."
	@echo "  Manifests expire a week after that epoch. Set it to current UTC Unix time to renew."
	@echo "  Override LUCID_NETWORK via /etc/phase/lucid.env in the guest to opt into peers."
	@echo ""
	@echo "$(COLOR_BOLD)Testing Targets:$(COLOR_RESET)"
	@echo "  $(COLOR_BLUE)test-qemu-x86$(COLOR_RESET)    - Test x86_64 image in QEMU"
	@echo "  $(COLOR_BLUE)test-qemu-arm$(COLOR_RESET)    - Test ARM64 image in QEMU"
	@echo ""
	@echo "$(COLOR_BOLD)Utility Targets:$(COLOR_RESET)"
	@echo "  $(COLOR_BLUE)download-kernel$(COLOR_RESET)  - Download kernel for current ARCH"
	@echo "  $(COLOR_BLUE)deps$(COLOR_RESET)             - Check/install dependencies"
	@echo "  $(COLOR_BLUE)verify$(COLOR_RESET)           - Verify build outputs"
	@echo "  $(COLOR_BLUE)dirs$(COLOR_RESET)             - Create build directories"
	@echo ""
	@echo "$(COLOR_BOLD)Configuration:$(COLOR_RESET)"
	@echo "  ARCH           = $(ARCH)"
	@echo "  VERSION        = $(VERSION)"
	@echo "  IMAGE_SIZE     = $(IMAGE_SIZE) MB"
	@echo "  BUILD_DIR      = $(BUILD_DIR)"
	@echo ""
	@echo "$(COLOR_BOLD)Examples:$(COLOR_RESET)"
	@echo "  make                    # Build x86_64 image"
	@echo "  make ARCH=arm64         # Build ARM64 image"
	@echo "  make test-qemu-x86      # Test in QEMU"
	@echo "  make clean all          # Clean rebuild"
	@echo ""

#------------------------------------------------------------------------------
# Directory Creation
#------------------------------------------------------------------------------

dirs:
	@echo "$(COLOR_YELLOW)→ Creating build directories...$(COLOR_RESET)"
	@mkdir -p $(BUILD_DIR)
	@mkdir -p $(ESP_BUILD)
	@mkdir -p $(INITRAMFS_BUILD)
	@mkdir -p $(ROOTFS_BUILD)
	@mkdir -p $(CACHE_BUILD)
	@mkdir -p $(KERNEL_DIR)
	@mkdir -p $(SCRIPTS_DIR)
	@echo "$(COLOR_GREEN)✓ Build directories created$(COLOR_RESET)"

#------------------------------------------------------------------------------
# Dependency Checking
#------------------------------------------------------------------------------

deps:
	@echo "$(COLOR_YELLOW)→ Checking dependencies...$(COLOR_RESET)"
	@printf "  mksquashfs: "; command -v $(MKSQUASHFS) >/dev/null && echo "$(COLOR_GREEN)OK$(COLOR_RESET)" || echo "$(COLOR_YELLOW)MISSING (install squashfs-tools)$(COLOR_RESET)"
	@printf "  mkfs.vfat:  "; command -v $(MKFS_FAT) >/dev/null && echo "$(COLOR_GREEN)OK$(COLOR_RESET)" || echo "$(COLOR_YELLOW)MISSING (install dosfstools)$(COLOR_RESET)"
	@printf "  mkfs.ext4:  "; command -v $(MKFS_EXT4) >/dev/null && echo "$(COLOR_GREEN)OK$(COLOR_RESET)" || echo "$(COLOR_YELLOW)MISSING (install e2fsprogs)$(COLOR_RESET)"
	@printf "  sgdisk:     "; command -v $(SGDISK) >/dev/null && echo "$(COLOR_GREEN)OK$(COLOR_RESET)" || echo "$(COLOR_YELLOW)MISSING (install gdisk)$(COLOR_RESET)"
	@printf "  qemu-x86:   "; command -v $(QEMU_X86) >/dev/null && echo "$(COLOR_GREEN)OK$(COLOR_RESET)" || echo "$(COLOR_YELLOW)MISSING (install qemu-system-x86)$(COLOR_RESET)"
	@printf "  qemu-arm:   "; command -v $(QEMU_ARM) >/dev/null && echo "$(COLOR_GREEN)OK$(COLOR_RESET)" || echo "$(COLOR_YELLOW)MISSING (install qemu-system-arm)$(COLOR_RESET)"
	@printf "  cpio:       "; command -v cpio >/dev/null && echo "$(COLOR_GREEN)OK$(COLOR_RESET)" || echo "$(COLOR_YELLOW)MISSING (install cpio)$(COLOR_RESET)"
	@printf "  gzip:       "; command -v gzip >/dev/null && echo "$(COLOR_GREEN)OK$(COLOR_RESET)" || echo "$(COLOR_YELLOW)MISSING (install gzip)$(COLOR_RESET)"
	@printf "  wget:       "; command -v wget >/dev/null && echo "$(COLOR_GREEN)OK$(COLOR_RESET)" || echo "$(COLOR_YELLOW)MISSING (install wget)$(COLOR_RESET)"
	@echo ""
	@echo "$(COLOR_BOLD)To install all dependencies on Ubuntu/Debian:$(COLOR_RESET)"
	@echo "  sudo apt-get install squashfs-tools dosfstools e2fsprogs gdisk \\"
	@echo "                       qemu-system-x86 qemu-system-arm cpio gzip wget \\"
	@echo "                       busybox-static systemd-boot-efi"

#------------------------------------------------------------------------------
# Kernel Download/Preparation
#------------------------------------------------------------------------------

download-kernel: dirs
	@echo "$(COLOR_YELLOW)→ Downloading kernel for $(ARCH)...$(COLOR_RESET)"
	@$(SCRIPTS_DIR)/download-kernel.sh --arch $(ARCH) --output $(KERNEL_DIR)
	@echo "$(COLOR_GREEN)✓ Kernel downloaded$(COLOR_RESET)"

kernel-x86_64: dirs
	@echo "$(COLOR_YELLOW)→ Preparing x86_64 kernel...$(COLOR_RESET)"
	@if [ ! -f "$(KERNEL_DIR)/vmlinuz-x86_64" ]; then \
		echo "  $(COLOR_RED)No kernel found at: $(KERNEL_DIR)/vmlinuz-x86_64$(COLOR_RESET)"; \
		echo ""; \
		echo "  Please run the kernel download script first:"; \
		echo "    $(COLOR_CYAN)./scripts/download-kernel.sh$(COLOR_RESET)"; \
		echo ""; \
		exit 1; \
	fi
	@echo "$(COLOR_GREEN)✓ x86_64 kernel ready$(COLOR_RESET)"

kernel-arm64: dirs
	@echo "$(COLOR_YELLOW)→ Preparing ARM64 kernel...$(COLOR_RESET)"
	@if [ ! -f "$(KERNEL_DIR)/vmlinuz-arm64" ]; then \
		echo "  $(COLOR_RED)No kernel found at: $(KERNEL_DIR)/vmlinuz-arm64$(COLOR_RESET)"; \
		echo ""; \
		echo "  Please run the kernel download script first:"; \
		echo "    $(COLOR_CYAN)./scripts/download-kernel.sh --arch arm64$(COLOR_RESET)"; \
		echo ""; \
		exit 1; \
	fi
	@echo "$(COLOR_GREEN)✓ ARM64 kernel ready$(COLOR_RESET)"

#------------------------------------------------------------------------------
# ESP Partition Build
#------------------------------------------------------------------------------

esp: dirs kernel-$(ARCH)
	@echo "$(COLOR_YELLOW)→ Building ESP partition for $(ARCH)...$(COLOR_RESET)"

	# Create ESP directory structure
	@mkdir -p $(ESP_BUILD)/EFI/BOOT
	@mkdir -p $(ESP_BUILD)/loader/entries
	@mkdir -p $(ESP_BUILD)/dtbs

	# Copy bootloader (prefer systemd-boot, fallback to GRUB)
	@if [ "$(ARCH)" = "x86_64" ]; then \
		if [ -f "$(SYSTEMD_BOOT_X86)" ]; then \
			echo "  Using systemd-boot (x86_64)"; \
			cp $(SYSTEMD_BOOT_X86) $(ESP_BUILD)/EFI/BOOT/BOOTX64.EFI; \
		elif command -v grub-mkstandalone >/dev/null 2>&1; then \
			echo "  Building GRUB EFI bootloader (x86_64)..."; \
			grub-mkstandalone -O x86_64-efi \
				-o $(ESP_BUILD)/EFI/BOOT/BOOTX64.EFI \
				--modules="part_gpt part_msdos fat normal linux boot configfile loopback chain search search_fs_file search_fs_uuid search_label" \
				--locales="" --fonts="" \
				"boot/grub/grub.cfg=$(ESP_SRC)/EFI/BOOT/grub.cfg"; \
		else \
			echo "$(COLOR_RED)  ERROR: No bootloader available!$(COLOR_RESET)"; \
			echo "  Install either: systemd-boot or grub-efi-amd64-bin"; \
			echo "    sudo apt install systemd-boot"; \
			echo "    sudo apt install grub-efi-amd64-bin"; \
			exit 1; \
		fi \
	elif [ "$(ARCH)" = "arm64" ]; then \
		if [ -f "$(SYSTEMD_BOOT_ARM)" ]; then \
			echo "  Using systemd-boot (ARM64)"; \
			cp $(SYSTEMD_BOOT_ARM) $(ESP_BUILD)/EFI/BOOT/BOOTAA64.EFI; \
		elif command -v grub-mkstandalone >/dev/null 2>&1; then \
			echo "  Building GRUB EFI bootloader (ARM64)..."; \
			grub-mkstandalone -O arm64-efi \
				-o $(ESP_BUILD)/EFI/BOOT/BOOTAA64.EFI \
				--modules="part_gpt part_msdos fat normal linux boot configfile loopback chain search search_fs_file search_fs_uuid search_label" \
				--locales="" --fonts="" \
				"boot/grub/grub.cfg=$(ESP_SRC)/EFI/BOOT/grub-arm64.cfg"; \
		else \
			echo "$(COLOR_RED)  ERROR: No bootloader available!$(COLOR_RESET)"; \
			echo "  Install either: systemd-boot or grub-efi-arm64-bin"; \
			exit 1; \
		fi \
	fi

	# Copy kernel
	@echo "  Copying kernel..."
	@cp $(KERNEL_DIR)/vmlinuz-$(ARCH) $(ESP_BUILD)/vmlinuz-$(ARCH)

	# Copy boot loader configuration
	@echo "  Copying boot configurations..."
	@cp -r $(ESP_SRC)/loader/loader.conf $(ESP_BUILD)/loader/
	@set -e; for entry in $(ESP_SRC)/loader/entries/*.conf; do \
		sed -e 's|/vmlinuz-x86_64|/vmlinuz-$(ARCH)|g' \
		    -e 's|/initramfs-x86_64.img|/initramfs-$(ARCH).img|g' \
		    -e 's|console=ttyS0,|console=$(SERIAL),|g' \
		    "$$entry" > "$(ESP_BUILD)/loader/entries/$${entry##*/}"; \
	done

	@echo "$(COLOR_GREEN)✓ ESP partition built$(COLOR_RESET)"

#------------------------------------------------------------------------------
# Initramfs Build
#------------------------------------------------------------------------------

initramfs: dirs
	@echo "$(COLOR_YELLOW)→ Building initramfs for $(ARCH)...$(COLOR_RESET)"

	# Create initramfs working directory
	@rm -rf $(INITRAMFS_BUILD)/work
	@mkdir -p $(INITRAMFS_BUILD)/work

	# Copy initramfs structure
	@echo "  Copying initramfs structure..."
	@cp -a $(INITRAMFS_SRC)/* $(INITRAMFS_BUILD)/work/

	# Ensure init script is executable
	@chmod +x $(INITRAMFS_BUILD)/work/init

	# Use target-architecture static tools. Without a trust anchor or kexec
	# the image can enter offline recovery but cannot hand off a netboot.
	@mkdir -p $(INITRAMFS_BUILD)/work/bin
	@cp "$(BUSYBOX)" $(INITRAMFS_BUILD)/work/bin/busybox
	@if [ -n "$(PHASE_ROOT_KEY)" ]; then \
		mkdir -p $(INITRAMFS_BUILD)/work/etc/phase && \
		cp "$(PHASE_ROOT_KEY)" $(INITRAMFS_BUILD)/work/etc/phase/root.pub; \
	else echo "No PHASE_ROOT_KEY supplied, network boot disabled"; fi
	@if [ -n "$(KEXEC_BIN)" ]; then cp "$(KEXEC_BIN)" $(INITRAMFS_BUILD)/work/bin/kexec; fi
	@if [ -n "$(FDTPUT_BIN)" ]; then cp "$(FDTPUT_BIN)" $(INITRAMFS_BUILD)/work/bin/fdtput; fi

	@if [ -n "$(JQ_BIN)" ]; then cp "$(JQ_BIN)" $(INITRAMFS_BUILD)/work/bin/jq; \
	elif [ -n "$(PHASE_ROOT_KEY)" ]; then echo "Set JQ_BIN to static jq or use make lab"; exit 1; fi
	@if [ -n "$(VM_MODULES)" ]; then mkdir -p $(INITRAMFS_BUILD)/work/lib && \
		cp -a "$(VM_MODULES)" $(INITRAMFS_BUILD)/work/lib/modules; fi
	@if [ -n "$(VM_FIRMWARE)" ] && [ -d "$(VM_FIRMWARE)" ]; then mkdir -p $(INITRAMFS_BUILD)/work/lib && \
		cp -a "$(VM_FIRMWARE)" $(INITRAMFS_BUILD)/work/lib/firmware; fi
	@if [ -n "$(WIFI_STAGE)" ] && [ -d "$(WIFI_STAGE)" ]; then \
		cp -a "$(WIFI_STAGE)/." $(INITRAMFS_BUILD)/work/; fi

	# Build and copy Phase binaries (if workspace crate is available)
	@echo "  Building Phase binaries..."
	@if [ -f "../crates/plasm/Cargo.toml" ]; then \
		if [ "$(ARCH)" = "x86_64" ]; then \
			EXPECTED_ELF="x86-64|x86_64|X86-64"; \
			SUGGESTED_TARGET="x86_64-unknown-linux-musl"; \
		elif [ "$(ARCH)" = "arm64" ]; then \
			EXPECTED_ELF="aarch64|AArch64"; \
			SUGGESTED_TARGET="aarch64-unknown-linux-musl"; \
		else \
			echo "$(COLOR_RED)  ERROR: Unsupported target ARCH=$(ARCH) (expected x86_64 or arm64)$(COLOR_RESET)"; \
			exit 1; \
		fi; \
		if [ -n "$(RUST_TARGET)" ]; then \
			CARGO_TARGET_FLAGS="--target $(RUST_TARGET)"; \
			BIN_DIR="../target/$(RUST_TARGET)/release"; \
		else \
			CARGO_TARGET_FLAGS=""; \
			BIN_DIR="../target/release"; \
		fi; \
		echo "  Preparing phase-discover, phase-verify, phase-fetch from crates/plasm..."; \
		if [ -n "$(PHASE_BIN_DIR)" ]; then \
			BIN_DIR="$(PHASE_BIN_DIR)"; \
		elif ! (cd .. && cargo build --release --locked $$CARGO_TARGET_FLAGS -p plasm --bin phase-discover --bin phase-verify --bin phase-fetch); then \
			echo "$(COLOR_RED)  ERROR: Phase helper build failed for ARCH=$(ARCH)$(COLOR_RESET)"; \
			exit 1; \
		fi; \
		for BIN_PATH in "$$BIN_DIR/phase-discover" "$$BIN_DIR/phase-verify" "$$BIN_DIR/phase-fetch" $(INITRAMFS_BUILD)/work/bin/*; do \
			if [ ! -f "$$BIN_PATH" ]; then \
				echo "$(COLOR_RED)  ERROR: Expected binary missing: $$BIN_PATH$(COLOR_RESET)"; \
				exit 1; \
			fi; \
			if command -v readelf >/dev/null 2>&1; then \
				ELF_INFO=$$(readelf -h "$$BIN_PATH" 2>/dev/null || true); \
				if ! printf '%s\n' "$$ELF_INFO" | grep -Eq "Class:[[:space:]]*ELF64" || \
				   ! printf '%s\n' "$$ELF_INFO" | grep -Eq "OS/ABI:.*(UNIX - System V|UNIX - GNU|UNIX - Linux)" || \
				   ! printf '%s\n' "$$ELF_INFO" | grep -Eiq "Machine:.*($$EXPECTED_ELF)"; then \
					echo "$(COLOR_RED)  ERROR: $$BIN_PATH is not a Linux $(ARCH) ELF binary.$(COLOR_RESET)"; \
					echo "  Refusing to install host-native or mismatched binary into Linux initramfs."; \
					echo "  Cross-compile statically for Linux (e.g. make ARCH=$(ARCH) RUST_TARGET=$$SUGGESTED_TARGET initramfs) or build inside a Linux container."; \
					exit 1; \
				fi; \
				if readelf -l "$$BIN_PATH" 2>/dev/null | grep -Eq "^[[:space:]]*INTERP[[:space:]]" || \
				   readelf -d "$$BIN_PATH" 2>/dev/null | grep -Eq "\(NEEDED\)"; then \
					echo "$(COLOR_RED)  ERROR: $$BIN_PATH is dynamically linked (requires shared libraries unavailable in minimal initramfs).$(COLOR_RESET)"; \
					echo "  Build statically linked musl binaries (e.g. make ARCH=$(ARCH) RUST_TARGET=$$SUGGESTED_TARGET initramfs)."; \
					exit 1; \
				fi; \
			elif command -v file >/dev/null 2>&1; then \
				FILE_INFO=$$(file -b "$$BIN_PATH" 2>/dev/null || true); \
				if ! printf '%s\n' "$$FILE_INFO" | grep -Eq "ELF 64-bit" || \
				   printf '%s\n' "$$FILE_INFO" | grep -Eiq "FreeBSD|OpenBSD|NetBSD|Solaris" || \
				   ! printf '%s\n' "$$FILE_INFO" | grep -Eiq "$$EXPECTED_ELF"; then \
					echo "$(COLOR_RED)  ERROR: $$BIN_PATH is not a Linux $(ARCH) ELF binary (detected: $$FILE_INFO).$(COLOR_RESET)"; \
					echo "  Refusing to install host-native or mismatched binary into Linux initramfs."; \
					echo "  Cross-compile statically for Linux (e.g. make ARCH=$(ARCH) RUST_TARGET=$$SUGGESTED_TARGET initramfs) or build inside a Linux container."; \
					exit 1; \
				fi; \
				if ! printf '%s\n' "$$FILE_INFO" | grep -Eiq "statically linked|static-pie linked" || \
				   printf '%s\n' "$$FILE_INFO" | grep -Eiq "dynamically linked"; then \
					echo "$(COLOR_RED)  ERROR: $$BIN_PATH is not statically linked (detected: $$FILE_INFO).$(COLOR_RESET)"; \
					echo "  Dynamically linked binaries cannot run in the minimal BusyBox initramfs without shared libs."; \
					echo "  Build statically linked musl binaries (e.g. make ARCH=$(ARCH) RUST_TARGET=$$SUGGESTED_TARGET initramfs)."; \
					exit 1; \
				fi; \
			else \
				echo "$(COLOR_RED)  ERROR: Neither readelf nor file is available to verify ELF target of $$BIN_PATH$(COLOR_RESET)"; \
				exit 1; \
			fi; \
		done; \
		cp "$$BIN_DIR/phase-discover" "$$BIN_DIR/phase-verify" "$$BIN_DIR/phase-fetch" $(INITRAMFS_BUILD)/work/bin/ && \
		echo "  $(COLOR_GREEN)OK: Phase binaries verified (static Linux $(ARCH) ELF) and installed$(COLOR_RESET)"; \
	else \
		echo "  $(COLOR_YELLOW)Error: crates/plasm/Cargo.toml not found$(COLOR_RESET)"; exit 1; \
	fi

	# Shared rootless newc writer normalizes ownership, inodes and mtimes.
	@BUSYBOX= $(SCRIPTS_DIR)/build-initramfs.sh --arch $(ARCH) \
		--source $(INITRAMFS_BUILD)/work --output $(INITRAMFS_BUILD)/initramfs-$(ARCH).img

	# Copy to ESP
	@cp $(INITRAMFS_BUILD)/initramfs-$(ARCH).img $(ESP_BUILD)/

	@echo "$(COLOR_GREEN)✓ Initramfs built: $(INITRAMFS_BUILD)/initramfs-$(ARCH).img$(COLOR_RESET)"
	@ls -lh $(INITRAMFS_BUILD)/initramfs-$(ARCH).img
	@echo "  Contents:"
	@cd $(INITRAMFS_BUILD)/work/bin && ls -la | head -20

#------------------------------------------------------------------------------
# Rootfs Build (Seed SquashFS)
#------------------------------------------------------------------------------

rootfs: dirs
	@echo "$(COLOR_YELLOW)→ Building seed rootfs (SquashFS)...$(COLOR_RESET)"

	# Create rootfs working directory
	@rm -rf $(ROOTFS_BUILD)/work
	@mkdir -p $(ROOTFS_BUILD)/work

	# Copy rootfs structure
	@echo "  Copying rootfs structure..."
	@cp -a $(ROOTFS_SRC)/* $(ROOTFS_BUILD)/work/

	# Create additional directories
	@cd $(ROOTFS_BUILD)/work && mkdir -p dev proc sys run tmp var/log var/cache var/lib var/tmp \
		usr/bin usr/sbin usr/lib etc/network etc/init.d
	@if [ -n "$(BUSYBOX)" ]; then \
		mkdir -p $(ROOTFS_BUILD)/work/bin && \
		cp "$(BUSYBOX)" $(ROOTFS_BUILD)/work/bin/busybox; \
	fi

	# Create version file
	@echo "Phase Boot $(VERSION)" > $(ROOTFS_BUILD)/work/etc/phase-version
	@echo "Architecture: $(ARCH)" >> $(ROOTFS_BUILD)/work/etc/phase-version
	@python3 -c 'import os,time; print(time.strftime("Build date: %Y-%m-%dT%H:%M:%SZ", time.gmtime(int(os.environ["SOURCE_DATE_EPOCH"]))))' >> $(ROOTFS_BUILD)/work/etc/phase-version

	@MKSQUASHFS=$(MKSQUASHFS) $(SCRIPTS_DIR)/build-rootfs.sh \
		--source $(ROOTFS_BUILD)/work --output $(ROOTFS_BUILD)/rootfs-$(ARCH).sqfs

	@echo "$(COLOR_GREEN)✓ Rootfs built: $(ROOTFS_BUILD)/rootfs-$(ARCH).sqfs$(COLOR_RESET)"
	@ls -lh $(ROOTFS_BUILD)/rootfs-$(ARCH).sqfs

#------------------------------------------------------------------------------
# Rootless VM image (single FAT32 volume, no persistent cache or loop devices)
#------------------------------------------------------------------------------

VM_EFI = $(if $(filter arm64,$(ARCH)),BOOTAA64.EFI,BOOTX64.EFI)
VM_INITRAMFS ?= $(INITRAMFS_BUILD)/initramfs-$(ARCH).img
VM_RDINIT ?= /init
VM_DISK = $(BUILD_DIR)/$(PROJECT)-$(ARCH)-vm.img

# An explicit VM_INITRAMFS lets the offline harness supply a recovery-only
# archive. The normal target still builds and checks the static Linux helpers.
vm: esp
ifeq ($(origin VM_INITRAMFS),file)
vm: initramfs
endif
vm:
	@set -eu; export TZ=UTC LC_ALL=C; \
	    test -f "$(VM_INITRAMFS)"; \
	    test -f "$(if $(filter arm64,$(ARCH)),$(SYSTEMD_BOOT_ARM),$(SYSTEMD_BOOT_X86))" || \
	        { echo "vm requires systemd-boot EFI for $(ARCH)"; exit 1; }; \
	    test ! -e "$(VM_DISK)" || { test -f "$(VM_DISK)" && test ! -L "$(VM_DISK)"; } || exit 1; \
	    stage=$$(mktemp -d "$(BUILD_DIR)/vm.XXXXXXXX"); \
	    trap 'rm -rf "$$stage"' EXIT; \
	    disk=$$stage/seed.img; \
	    sed -e 's/^default .*/default private.conf/' -e 's/^timeout .*/timeout 0/' \
	        $(ESP_BUILD)/loader/loader.conf > "$$stage/loader.conf"; \
	    sed 's|^options |options rdinit=$(VM_RDINIT) |' \
	        $(ESP_BUILD)/loader/entries/private.conf > "$$stage/private.conf"; \
	    mformat -i "$$disk" -C -F -T 262144 -N 50484153 -v PHASE_ESP ::; \
	    mmd -i "$$disk" ::/EFI ::/EFI/BOOT ::/loader ::/loader/entries; \
	    mcopy -i "$$disk" $(ESP_BUILD)/EFI/BOOT/$(VM_EFI) ::/EFI/BOOT/; \
	    mcopy -i "$$disk" "$$stage/loader.conf" ::/loader/; \
	    mcopy -i "$$disk" $(ESP_BUILD)/loader/entries/internet.conf \
	        $(ESP_BUILD)/loader/entries/local.conf "$$stage/private.conf" ::/loader/entries/; \
	    mcopy -i "$$disk" $(ESP_BUILD)/vmlinuz-$(ARCH) ::/; \
	    mcopy -i "$$disk" "$(VM_INITRAMFS)" ::/initramfs-$(ARCH).img; \
	    mv "$$disk" "$(VM_DISK)"
	@echo "VM image: $(VM_DISK)"

#------------------------------------------------------------------------------
# Full USB Image Assembly
#------------------------------------------------------------------------------

image: esp initramfs rootfs
	@echo "$(COLOR_YELLOW)→ Assembling USB image: $(IMAGE_NAME)...$(COLOR_RESET)"

	# Create empty image file
	@echo "  Creating $(IMAGE_SIZE)MB disk image..."
	@$(DD) if=/dev/zero of=$(BUILD_DIR)/$(IMAGE_NAME) bs=1M count=$(IMAGE_SIZE) status=progress 2>/dev/null || \
		$(DD) if=/dev/zero of=$(BUILD_DIR)/$(IMAGE_NAME) bs=1M count=$(IMAGE_SIZE)

	# Create GPT partition table
	@echo "  Creating GPT partition table..."
	@$(SGDISK) -Z $(BUILD_DIR)/$(IMAGE_NAME) >/dev/null 2>&1 || true
	@$(SGDISK) -n 1:0:+$(ESP_SIZE)M -t 1:ef00 -c 1:"EFI System" $(BUILD_DIR)/$(IMAGE_NAME) >/dev/null
	@$(SGDISK) -n 2:0:+$(ROOTFS_SIZE)M -t 2:8300 -c 2:"Phase Seed" $(BUILD_DIR)/$(IMAGE_NAME) >/dev/null
	@$(SGDISK) -n 3:0:+$(CACHE_SIZE)M -t 3:8300 -c 3:"Phase Cache" $(BUILD_DIR)/$(IMAGE_NAME) >/dev/null
	@$(SGDISK) -p $(BUILD_DIR)/$(IMAGE_NAME) >/dev/null

	# Set up loop device and format partitions
	@echo "  Formatting partitions (requires sudo)..."
	@echo "  $(COLOR_YELLOW)Note: The following commands require root privileges$(COLOR_RESET)"
	@bash $(SCRIPTS_DIR)/build-image.sh $(BUILD_DIR)/$(IMAGE_NAME) $(ESP_BUILD) $(ROOTFS_BUILD)/rootfs-$(ARCH).sqfs

	@echo "$(COLOR_GREEN)$(COLOR_BOLD)✓ USB image created: $(BUILD_DIR)/$(IMAGE_NAME)$(COLOR_RESET)"
	@ls -lh $(BUILD_DIR)/$(IMAGE_NAME)

#------------------------------------------------------------------------------
# QEMU Testing
#------------------------------------------------------------------------------

test-qemu-x86: ARCH=x86_64
test-qemu-x86:
	@echo "$(COLOR_YELLOW)→ Testing x86_64 image in QEMU...$(COLOR_RESET)"
	@if [ ! -f "$(BUILD_DIR)/phase-boot-x86_64.img" ]; then \
		echo "$(COLOR_YELLOW)Image not found. Building first...$(COLOR_RESET)"; \
		$(MAKE) ARCH=x86_64 all; \
	fi
	@echo "  Starting QEMU (press Ctrl+A then X to exit)..."
	@echo ""
	@OVMF_FW=""; \
	for fw in /usr/share/ovmf/OVMF.fd /usr/share/OVMF/OVMF_CODE.fd /usr/share/edk2/ovmf/OVMF_CODE.fd /opt/homebrew/share/qemu/edk2-x86_64-code.fd /usr/local/share/qemu/edk2-x86_64-code.fd; do \
		if [ -f "$$fw" ]; then OVMF_FW="$$fw"; break; fi; \
	done; \
	if [ -z "$$OVMF_FW" ]; then \
		echo "$(COLOR_RED)ERROR: No x86_64 UEFI firmware (OVMF/EDK2) found.$(COLOR_RESET)"; \
		exit 1; \
	fi; \
	$(QEMU_X86) \
		-machine q35 \
		-cpu qemu64 \
		-m 2048 \
		-bios "$$OVMF_FW" \
		-drive file=$(BUILD_DIR)/phase-boot-x86_64.img,format=raw,if=virtio \
		-net nic,model=virtio \
		-net user \
		-serial stdio \
		-display none

test-qemu-arm: ARCH=arm64
test-qemu-arm:
	@echo "$(COLOR_YELLOW)→ Testing ARM64 image in QEMU...$(COLOR_RESET)"
	@if [ ! -f "$(BUILD_DIR)/phase-boot-arm64.img" ]; then \
		echo "$(COLOR_YELLOW)Image not found. Building first...$(COLOR_RESET)"; \
		$(MAKE) ARCH=arm64 all; \
	fi
	@echo "  Starting QEMU (press Ctrl+A then X to exit)..."
	@echo ""
	@EFI_FW=""; \
	for fw in /usr/share/qemu-efi-aarch64/QEMU_EFI.fd /usr/share/AAVMF/AAVMF_CODE.fd /opt/homebrew/share/qemu/edk2-aarch64-code.fd /usr/local/share/qemu/edk2-aarch64-code.fd; do \
		if [ -f "$$fw" ]; then EFI_FW="$$fw"; break; fi; \
	done; \
	if [ -z "$$EFI_FW" ]; then \
		echo "$(COLOR_RED)ERROR: No ARM64 UEFI firmware (QEMU_EFI/EDK2) found.$(COLOR_RESET)"; \
		exit 1; \
	fi; \
	$(QEMU_ARM) \
		-machine virt \
		-cpu cortex-a57 \
		-m 2048 \
		-bios "$$EFI_FW" \
		-drive file=$(BUILD_DIR)/phase-boot-arm64.img,format=raw,if=virtio \
		-net nic,model=virtio \
		-net user \
		-serial stdio \
		-display none

#------------------------------------------------------------------------------
# Verification
#------------------------------------------------------------------------------

verify:
	@echo "$(COLOR_YELLOW)→ Verifying build outputs...$(COLOR_RESET)"
	@printf "  ESP directory:     "; [ -d "$(ESP_BUILD)" ] && echo "$(COLOR_GREEN)OK$(COLOR_RESET)" || echo "$(COLOR_YELLOW)MISSING$(COLOR_RESET)"
	@printf "  Kernel:            "; [ -f "$(ESP_BUILD)/vmlinuz-$(ARCH)" ] && echo "$(COLOR_GREEN)OK$(COLOR_RESET)" || echo "$(COLOR_YELLOW)MISSING$(COLOR_RESET)"
	@printf "  Initramfs:         "; [ -f "$(INITRAMFS_BUILD)/initramfs-$(ARCH).img" ] && echo "$(COLOR_GREEN)OK$(COLOR_RESET)" || echo "$(COLOR_YELLOW)MISSING$(COLOR_RESET)"
	@printf "  Rootfs:            "; [ -f "$(ROOTFS_BUILD)/rootfs-$(ARCH).sqfs" ] && echo "$(COLOR_GREEN)OK$(COLOR_RESET)" || echo "$(COLOR_YELLOW)MISSING$(COLOR_RESET)"
	@printf "  USB Image:         "; [ -f "$(BUILD_DIR)/$(IMAGE_NAME)" ] && echo "$(COLOR_GREEN)OK$(COLOR_RESET)" || echo "$(COLOR_YELLOW)MISSING$(COLOR_RESET)"
	@if [ -f "$(BUILD_DIR)/$(IMAGE_NAME)" ]; then \
		echo ""; \
		echo "$(COLOR_BOLD)Image details:$(COLOR_RESET)"; \
		ls -lh $(BUILD_DIR)/$(IMAGE_NAME); \
		echo ""; \
		echo "$(COLOR_BOLD)Partition table:$(COLOR_RESET)"; \
		$(SGDISK) -p $(BUILD_DIR)/$(IMAGE_NAME) 2>/dev/null || fdisk -l $(BUILD_DIR)/$(IMAGE_NAME) 2>/dev/null || true; \
	fi

#------------------------------------------------------------------------------
# Clean
#------------------------------------------------------------------------------

clean:
	@echo "$(COLOR_YELLOW)→ Cleaning build artifacts...$(COLOR_RESET)"
	@rm -rf $(BUILD_DIR)
	@echo "$(COLOR_GREEN)✓ Clean complete$(COLOR_RESET)"

# Signed two-kernel QEMU lab. Keep the private key outside the served tree.
CPU = $(if $(filter arm64,$(ARCH)),aarch64,x86_64)
DEB_ARCH = $(if $(filter arm64,$(ARCH)),arm64,amd64)
LAB = $(abspath $(BUILD_DIR)/$(ARCH))
TOOLS = phase-boot-tools:$(ARCH)
RUN_TOOLS = docker run --rm -v "$(abspath ..):/src:ro" -v "$(LAB):/out" \
	-e CPU=$(CPU) -e ARCH=$(ARCH) -e SOURCE_DATE_EPOCH

.PHONY: vm-tools linux-bins
vm-tools:
	@case "$(ARCH)" in x86_64|arm64) ;; *) exit 2 ;; esac
	@mkdir -p "$(LAB)"
	docker build --build-arg CPU=$(CPU) --target tools -t $(TOOLS) - < scripts/Dockerfile.vm

linux-bins: vm-tools
	$(RUN_TOOLS) -v phase-boot-cargo-$(ARCH):/cache $(TOOLS) boot/scripts/build-linux.sh

.PHONY: vm-pack
vm-pack:
	docker build --build-arg CPU=$(CPU) --build-arg DEB_ARCH=$(DEB_ARCH) --target pack \
		-t phase-boot-pack:$(ARCH) - < scripts/Dockerfile.vm

LAB_PORT ?= 18080
LAB_HOST ?= 10.0.2.2
USB_LAB = $(abspath $(BUILD_DIR)/x86_64-usb)
USB_IMG = $(USB_LAB)/phase-boot-x86_64-usb.img
USB_BOOTSTRAP ?=
USB_PROVIDER ?=
# Internet-default USB (usb-internet). Public HTTPS mirrors and /v1/time
# signers; every key is optional and embedded in the seed, never the cmdline.
USB_INTERNET_IMG = $(USB_LAB)/internet/phase-boot-x86_64-usb.img
# Defaults come from configs/bootstrap-nodes.toml (boot_mirror, time_url).
BOOTSTRAP_NODES = configs/bootstrap-nodes.toml
bootstrap_field = $(shell python3 -c 'import sys, tomllib; print(" ".join(n[sys.argv[2]] for n in tomllib.load(open(sys.argv[1], "rb")).get("bootstrap", []) if n.get(sys.argv[2])))' $(BOOTSTRAP_NODES) $(1))
PHASE_MIRRORS ?= $(call bootstrap_field,boot_mirror)
PHASE_TIME_MIRRORS ?= $(call bootstrap_field,time_url)
PHASE_MIN_GENERATION ?=
PHASE_DELEGATION ?=
PHASE_TIME_KEY ?=
PHASE_PUBLISHER_KEY ?=
PHASE_OFFLINE_TARGET ?=
.PHONY: lab lab-kernel lab-images lab-provider demo1 demo2 demo3 demo3-uefi check-rtc usb-lab usb-kernel burn-usb
.PHONY: usb-seed usb-internet uki
lab-kernel:
	@scripts/download-kernel.sh --vm --arch $(ARCH) --output "$(LAB)/kernel"

lab: linux-bins vm-pack lab-kernel
	$(MAKE) lab-images

lab-images:
	$(RUN_TOOLS) --network none -e LAB_PORT=$(LAB_PORT) -e LAB_HOST=$(LAB_HOST) phase-boot-pack:$(ARCH) boot/scripts/build-linux.sh pack

# Bare-metal physical USB image (generic Debian 13 amd64 kernel + physical NIC/USB-HID + GPT UEFI ESP).
usb-kernel:
	@scripts/download-kernel.sh --usb --arch x86_64 --output "$(USB_LAB)/kernel"

# Seed initramfs, physical kernel and signed lab target shared by usb-lab and usb-internet.
usb-seed: ARCH=x86_64
usb-seed:
	@mkdir -p "$(USB_LAB)"
	$(MAKE) vm-tools ARCH=x86_64
	docker run --rm -v "$(abspath ..):/src:ro" -v "$(USB_LAB):/out" \
		-e CPU=x86_64 -e ARCH=x86_64 -e SOURCE_DATE_EPOCH \
		-v phase-boot-cargo-x86_64:/cache phase-boot-tools:x86_64 boot/scripts/build-linux.sh
	$(MAKE) vm-pack ARCH=x86_64
	$(MAKE) usb-kernel
	docker run --rm -v "$(abspath ..):/src:ro" -v "$(USB_LAB):/out" \
		-e CPU=x86_64 -e ARCH=x86_64 -e SOURCE_DATE_EPOCH -e SIGN_EPOCH="$${SIGN_EPOCH:-$$(date -u +%s)}" --network none \
		-e LAB_PORT=$(LAB_PORT) -e LAB_HOST=$(LAB_HOST) \
		phase-boot-pack:x86_64 boot/scripts/build-linux.sh pack

usb-lab: ARCH=x86_64
usb-lab: usb-seed
	@scripts/build-usb-image.sh --rootless-esp --arch x86_64 \
		--kernel "$(USB_LAB)/kernel/vmlinuz-x86_64" \
		--initramfs "$(USB_LAB)/seed.img" \
		--efi-loader "$(USB_LAB)/kernel/loader.efi" \
		--output "$(USB_IMG)" \
		$(if $(USB_BOOTSTRAP),--bootstrap "$(USB_BOOTSTRAP)",) \
		$(if $(USB_PROVIDER),--provider "$(USB_PROVIDER)",)
	@echo "Ready to burn: make -C boot burn-usb"

# Internet-default verified USB: default menu entry boots Internet (Verified),
# plus Local LAN and Private Offline (the embedded LUCID target with
# PHASE_OFFLINE_TARGET=1, else offline seed recovery). Without PHASE_ROOT_KEY
# the seed keeps the lab key from usb-seed: development images only.
usb-internet: ARCH=x86_64
usb-internet: usb-seed
	@mkdir -p "$(dir $(USB_INTERNET_IMG))"
	@scripts/build-usb-image.sh --rootless-esp --internet-mode --arch x86_64 \
		--kernel "$(USB_LAB)/kernel/vmlinuz-x86_64" \
		--initramfs "$(USB_LAB)/seed.img" \
		--efi-loader "$(USB_LAB)/kernel/loader.efi" \
		--output "$(USB_INTERNET_IMG)" \
		$(foreach url,$(PHASE_MIRRORS),--mirror '$(url)') \
		$(foreach url,$(PHASE_TIME_MIRRORS),--time-mirror '$(url)') \
		$(if $(PHASE_MIN_GENERATION),--min-generation '$(PHASE_MIN_GENERATION)',) \
		$(if $(PHASE_ROOT_KEY),--root-key "$(PHASE_ROOT_KEY)",) \
		$(if $(PHASE_DELEGATION),--delegation "$(PHASE_DELEGATION)",) \
		$(if $(PHASE_TIME_KEY),--time-key "$(PHASE_TIME_KEY)",) \
		$(if $(PHASE_PUBLISHER_KEY),--publisher-key "$(PHASE_PUBLISHER_KEY)",) \
		$(if $(filter 1,$(PHASE_OFFLINE_TARGET)),--offline-target-kernel "$(USB_LAB)/provider/stable/x86_64/kernel" \
			--offline-target-initramfs "$(USB_LAB)/provider/stable/x86_64/initramfs",) \
		$(if $(USB_BOOTSTRAP),--bootstrap "$(USB_BOOTSTRAP)",) \
		$(if $(USB_PROVIDER),--provider "$(USB_PROVIDER)",)
	@echo "Internet USB image: $(USB_INTERNET_IMG)"
	@echo "Burn: make -C boot burn-usb IMAGE=$(USB_INTERNET_IMG)"
	@echo "Sign for download: scripts/sign-release.py sign-manifest ... --usb-image $(USB_INTERNET_IMG)"

burn-usb:
	@scripts/write-usb.sh --image "$(or $(IMAGE),$(USB_IMG))" $(if $(DEVICE),--device "$(DEVICE)",)

# Reproducible Unified Kernel Image (Secure Boot foundation via boot/scripts/build-uki.sh).
UKI_CMDLINE ?= console=ttyS0,115200 console=tty0 phase.mode=internet phase.nowrite=true phase.cache=false ro
UKI_OS_RELEASE ?= /etc/os-release
uki: ARCH=x86_64
uki:
	@scripts/build-uki.sh \
		--kernel "$(or $(UKI_KERNEL),$(USB_LAB)/kernel/vmlinuz-$(ARCH))" \
		--initramfs "$(or $(UKI_INITRAMFS),$(USB_LAB)/seed.img)" \
		--cmdline "$(UKI_CMDLINE)" \
		--os-release "$(UKI_OS_RELEASE)" \
		--stub "$(or $(UKI_STUB),$(USB_LAB)/kernel/linux$(if $(filter arm64,$(ARCH)),aa64,x64).efi.stub)" \
		--output "$(or $(UKI_OUTPUT),$(BUILD_DIR)/phase-boot-$(ARCH).efi)" \
		$(if $(UKI_SIGN_KEY),--sign-key "$(UKI_SIGN_KEY)",) \
		$(if $(UKI_SIGN_CERT),--sign-cert "$(UKI_SIGN_CERT)",)

ifndef PLASMD
PLASMD = $(abspath $(BUILD_DIR)/host/debug/plasmd)
lab-provider:
	@CARGO_TARGET_DIR="$(abspath $(BUILD_DIR)/host)" cargo build --locked -p plasm --bin plasmd
endif

demo2 demo3 demo3-uefi check-rtc: lab-provider
demo1 demo2 demo3 demo3-uefi check-rtc:
	@PLASMD="$(PLASMD)" LAB_PORT=$(LAB_PORT) tests/qemu-smoke.sh $@ $(ARCH) "$(LAB)"
