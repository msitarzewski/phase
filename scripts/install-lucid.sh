#!/usr/bin/env bash
# SPDX-License-Identifier: Apache-2.0

# Verified installer for LUCID (`lucidd` CLI + optional systemd user unit on
# Linux or `LUCID.app` on macOS Apple Silicon and Intel). Downloads from GitHub
# Releases (or reads a local release directory via `--from-dir`) and verifies
# SHA-256 checksums fail-closed before extracting or installing anything.
# Intel Macs get the consumer-first build: it uses models on the Trusted Circle
# or the Public Pool and never hosts local model weights.

set -euo pipefail

REPO="${PHASE_RELEASE_REPO:-msitarzewski/phase}"
TAG="${PHASE_RELEASE_TAG:-latest}"
PREFIX="${HOME}/.local"
FROM_DIR=""
INSTALL_APP=0
INSTALL_SYSTEMD=0
SETUP_RELAY_IP=""
INCLUDE_PRERELEASE=0

usage() {
    cat <<'EOF'
Install verified LUCID release artifacts (zero manual copy/paste).

Usage:
  scripts/install-lucid.sh [OPTIONS]

Options:
  --repo OWNER/REPO     GitHub repository (default: msitarzewski/phase)
  --tag TAG             Release tag (e.g. v0.2.0) or 'latest' (default: latest stable)
  --prerelease          Allow prerelease / release-candidate tags when --tag is 'latest'
  --from-dir PATH       Install from a local directory containing the archive + SHA256SUMS.txt
  --prefix DIR          Install prefix for `bin/lucidd` (default: ~/.local)
  --app                 macOS only (Apple Silicon or Intel): install LUCID.app to ~/Applications/LUCID.app
  --install-systemd     Linux only: install user systemd service + example env (never overwrites existing env)
  --setup-relay IP      Linux only: install systemd unit, write infrastructure.env with IP, and print next steps
  -h, --help            Show this help
EOF
}

while [[ $# -gt 0 ]]; do
    case "$1" in
        --repo) REPO="$2"; shift 2 ;;
        --tag) TAG="$2"; shift 2 ;;
        --prerelease) INCLUDE_PRERELEASE=1; shift ;;
        --from-dir) FROM_DIR="$2"; shift 2 ;;
        --prefix) PREFIX="$2"; shift 2 ;;
        --app) INSTALL_APP=1; shift ;;
        --install-systemd) INSTALL_SYSTEMD=1; shift ;;
        --setup-relay) SETUP_RELAY_IP="$2"; INSTALL_SYSTEMD=1; shift 2 ;;
        -h|--help) usage; exit 0 ;;
        *) echo "ERROR: unknown argument: $1" >&2; usage >&2; exit 1 ;;
    esac
done

# A macOS sysctl value, "absent" when the kernel has no such key (Intel Macs
# and older macOS have no Rosetta keys), or "error" when the probe itself fails.
sysctl_probe() {
    local out
    if out="$(/usr/sbin/sysctl -n "$1" 2>&1)"; then
        printf '%s' "$out"
    elif [[ "$out" == *"unknown oid"* ]]; then
        printf 'absent'
    else
        printf 'error'
    fi
}

detect_target() {
    local os arch
    os="$(uname -s)"
    arch="$(uname -m)"
    case "${os}:${arch}" in
        Linux:x86_64)   echo "x86_64-unknown-linux-gnu" ;;
        Linux:aarch64|Linux:arm64) echo "aarch64-unknown-linux-gnu" ;;
        Darwin:arm64)   echo "aarch64-apple-darwin" ;;
        Darwin:x86_64)
            # A shell under Rosetta 2 reports x86_64 on Apple Silicon; install
            # the native arm64 build there, and the Intel build only on
            # confirmed Intel hardware, never because a probe failed.
            local translated arm64_hw
            translated="$(sysctl_probe sysctl.proc_translated)"
            arm64_hw="$(sysctl_probe hw.optional.arm64)"
            if [[ "$translated" == "1" || "$arm64_hw" == "1" ]]; then
                echo "aarch64-apple-darwin"
            elif [[ ( "$translated" == "0" || "$translated" == "absent" ) && ( "$arm64_hw" == "0" || "$arm64_hw" == "absent" ) ]]; then
                echo "x86_64-apple-darwin"
            else
                echo "ERROR: could not tell whether this Mac is Intel or Apple Silicon (sysctl.proc_translated: ${translated}, hw.optional.arm64: ${arm64_hw})" >&2
                exit 1
            fi
            ;;
        *)
            echo "ERROR: unsupported platform ${os}/${arch}" >&2
            exit 1
            ;;
    esac
}

print_intel_mac_note() {
    [[ "$TARGET" == "x86_64-apple-darwin" ]] || return 0
    cat <<'EOF'

Intel Mac: LUCID runs consumer-first here and never downloads or hosts local
model weights. Text chat and $agent specialists work on the Public Pool or your
Trusted Circle; MCP tools and the Capability Mesh run through a Trusted Circle.
EOF
    if [[ "$INSTALL_APP" -eq 1 ]]; then
        echo "Open LUCID, then choose Start Chatting Now or Join a Trusted Circle."
    else
        echo "Start the daemon in consume-only mode and leave it running:"
        echo "  ${PREFIX}/bin/lucidd --mode consume-only"
        echo "Then, from another terminal, join your Trusted Circle:"
        echo "  ${PREFIX}/bin/lucidd join <invite link or spoken code>"
    fi
}

# The Mach-O architecture (as lipo spells it) a macOS build for TARGET must be.
expected_macho_arch() {
    case "$TARGET" in
        aarch64-apple-darwin) echo "arm64" ;;
        x86_64-apple-darwin) echo "x86_64" ;;
        *) echo "ERROR: no Mach-O architecture for ${TARGET}" >&2; exit 1 ;;
    esac
}

# Refuse a staged binary that is not a thin Mach-O for exactly this Mac's
# architecture. lipo ships with the developer tools; without them /usr/bin/lipo
# is only an installer prompt, so read the same answer from file(1) instead.
assert_macho_arch() {
    local bin="$1" label="${2:-$(basename "$1")}" expected archs desc
    expected="$(expected_macho_arch)"
    if /usr/bin/xcode-select -p >/dev/null 2>&1; then
        archs="$(lipo -archs "$bin" 2>/dev/null)" || archs=""
    else
        desc="$(/usr/bin/file -b "$bin")"
        case "$desc" in
            "Mach-O 64-bit executable "*) archs="${desc#Mach-O 64-bit executable }" ;;
            *) archs="" ;;
        esac
    fi
    if [[ "$archs" != "$expected" ]]; then
        echo "ERROR: ${label} is built for '${archs:-unknown}', not this Mac (${expected}); refusing to install it" >&2
        exit 1
    fi
}

sha256_file() {
    if command -v sha256sum >/dev/null 2>&1; then
        sha256sum "$1" | awk '{ print $1 }'
    elif command -v shasum >/dev/null 2>&1; then
        shasum -a 256 "$1" | awk '{ print $1 }'
    else
        echo "ERROR: sha256sum or shasum is required" >&2
        exit 1
    fi
}

verify_checksum() {
    local sums_file="$1"
    local archive_path="$2"
    local archive_name expected actual
    archive_name="$(basename "$archive_path")"
    expected="$(awk -v name="$archive_name" '$2 == name || $2 == "*" name { print $1 }' "$sums_file" | tr '[:upper:]' '[:lower:]')"
    if [[ ! "$expected" =~ ^[0-9a-f]{64}$ ]]; then
        echo "ERROR: expected exactly one valid SHA-256 entry for ${archive_name} in $(basename "$sums_file")" >&2
        exit 1
    fi
    actual="$(sha256_file "$archive_path")"
    if [[ "$actual" != "$expected" ]]; then
        echo "ERROR: SHA-256 mismatch for ${archive_name}: expected ${expected}, got ${actual}" >&2
        exit 1
    fi
    echo "Verified SHA-256 (${archive_name}): ${actual}"
}

TARGET="$(detect_target)"
if [[ "$INSTALL_APP" -eq 1 && "$TARGET" != *-apple-darwin ]]; then
    echo "ERROR: --app is only supported on macOS" >&2
    exit 1
fi
if [[ "$INSTALL_SYSTEMD" -eq 1 && "$(uname -s)" != "Linux" ]]; then
    echo "ERROR: --install-systemd is only supported on Linux" >&2
    exit 1
fi

if [[ ! "$REPO" =~ ^[A-Za-z0-9_.-]+/[A-Za-z0-9_.-]+$ ]]; then
    echo "ERROR: --repo must be in OWNER/REPO form" >&2
    exit 1
fi

TMP_DIR="$(mktemp -d)"
# Staged siblings beside the install target, removed unless swapped in.
STAGED_SIBLING=""
cleanup() {
    rm -rf "$TMP_DIR"
    if [[ -n "$STAGED_SIBLING" ]]; then
        rm -rf "$STAGED_SIBLING"
    fi
}
trap cleanup EXIT

SUMS_FILE="$TMP_DIR/SHA256SUMS.txt"

if [[ -z "$FROM_DIR" && "$TAG" == "latest" ]]; then
    if [[ "$INCLUDE_PRERELEASE" -eq 1 ]]; then
        echo "Resolving the latest published LUCID release (including prereleases)..."
        RELEASES_URL="https://api.github.com/repos/${REPO}/releases?per_page=1"
    else
        echo "Resolving the latest stable LUCID release..."
        RELEASES_URL="https://api.github.com/repos/${REPO}/releases/latest"
    fi
    RELEASES_JSON="$(curl -fsSL --proto '=https' --tlsv1.2 \
        -H 'Accept: application/vnd.github+json' \
        -H 'User-Agent: LUCID-Installer' \
        "$RELEASES_URL")"
    TAG="$(printf '%s' "$RELEASES_JSON" | tr -d '\r\n' \
        | sed -n 's/.*"tag_name"[[:space:]]*:[[:space:]]*"\([^"]*\)".*/\1/p')"
    if [[ -z "$TAG" ]]; then
        echo "ERROR: GitHub did not return a latest release tag for ${REPO} (pass --prerelease for preview builds)" >&2
        exit 1
    fi
    if [[ "$INCLUDE_PRERELEASE" -eq 0 && "$TAG" == *-* ]]; then
        echo "ERROR: resolved tag ${TAG} is a prerelease; pass --prerelease to install preview builds" >&2
        exit 1
    fi
fi

if [[ -n "$FROM_DIR" || "$TAG" != "latest" ]]; then
    if [[ ! "$TAG" =~ ^[A-Za-z0-9][A-Za-z0-9._-]*$ ]]; then
        echo "ERROR: release tag contains unsupported characters: ${TAG}" >&2
        exit 1
    fi
fi

if [[ -n "$FROM_DIR" ]]; then
    cp "$FROM_DIR/SHA256SUMS.txt" "$SUMS_FILE"
else
    BASE_URL="https://github.com/${REPO}/releases/download/${TAG}"
    curl -fsSL --proto '=https' --tlsv1.2 "${BASE_URL}/SHA256SUMS.txt" -o "$SUMS_FILE"
fi

if [[ "$INSTALL_APP" -eq 1 ]]; then
    ARCHIVE_NAME="$(awk -v suffix="-${TARGET}.zip" '$2 ~ /^LUCID-/ && substr($2, length($2)-length(suffix)+1) == suffix { print $2; exit }' "$SUMS_FILE")"
else
    ARCHIVE_NAME="$(awk -v suffix="-${TARGET}.tar.gz" '$2 ~ /^lucidd-/ && substr($2, length($2)-length(suffix)+1) == suffix { print $2; exit }' "$SUMS_FILE")"
fi

if [[ -z "$ARCHIVE_NAME" ]]; then
    echo "ERROR: could not locate matching archive for ${TARGET} in SHA256SUMS.txt" >&2
    if [[ "$TARGET" == "x86_64-apple-darwin" ]]; then
        echo "This release predates Intel Mac builds; install a newer LUCID release." >&2
    fi
    exit 1
fi
if [[ "$ARCHIVE_NAME" == */* || "$ARCHIVE_NAME" == *"\\"* || "$ARCHIVE_NAME" != "$(basename "$ARCHIVE_NAME")" ]]; then
    echo "ERROR: archive name in SHA256SUMS.txt is not a plain file name" >&2
    exit 1
fi

ARCHIVE_PATH="$TMP_DIR/$ARCHIVE_NAME"
if [[ -n "$FROM_DIR" ]]; then
    cp "$FROM_DIR/$ARCHIVE_NAME" "$ARCHIVE_PATH"
else
    echo "Downloading ${ARCHIVE_NAME} from ${REPO} release ${TAG}..."
    curl -fsSL --proto '=https' --tlsv1.2 "${BASE_URL}/${ARCHIVE_NAME}" -o "$ARCHIVE_PATH"
fi

verify_checksum "$SUMS_FILE" "$ARCHIVE_PATH"

is_real_dir() {
    [[ -d "$1" && ! -L "$1" ]]
}

if [[ "$INSTALL_APP" -eq 1 ]]; then
    APP_STAGE="$TMP_DIR/app"
    APP_DIR="$HOME/Applications"
    APP_DST="$APP_DIR/LUCID.app"
    mkdir -p "$APP_STAGE" "$APP_DIR"
    ditto -x -k "$ARCHIVE_PATH" "$APP_STAGE"
    for dir in "$APP_STAGE/LUCID.app" "$APP_STAGE/LUCID.app/Contents" "$APP_STAGE/LUCID.app/Contents/MacOS"; do
        if ! is_real_dir "$dir"; then
            echo "ERROR: archive did not contain LUCID.app with a real ${dir#"$APP_STAGE"/} directory" >&2
            exit 1
        fi
    done
    # Both the desktop binary and its lucidd sidecar must be regular,
    # non-symlink executables built for this Mac.
    for name in lucid-desktop lucidd; do
        bin="$APP_STAGE/LUCID.app/Contents/MacOS/$name"
        if [[ ! -f "$bin" || -L "$bin" || ! -x "$bin" ]]; then
            echo "ERROR: LUCID.app is missing Contents/MacOS/$name as a regular, non-symlink executable" >&2
            exit 1
        fi
        assert_macho_arch "$bin"
    done
    if [[ -e "$APP_DST" || -L "$APP_DST" ]] && ! is_real_dir "$APP_DST"; then
        echo "ERROR: $APP_DST is not a real directory (symlink or file); remove it and re-run" >&2
        exit 1
    fi

    # Verify the copy that will actually be swapped in, beside the old bundle.
    STAGED_SIBLING="$APP_DIR/.LUCID.app.new-$$"
    rm -rf "$STAGED_SIBLING"
    ditto "$APP_STAGE/LUCID.app" "$STAGED_SIBLING"
    if [[ "${LUCID_INSTALL_ALLOW_UNSIGNED:-0}" != "1" ]]; then
        codesign --verify --deep --strict \
            -R '=identifier "net.phasebased.lucid" and anchor apple generic and certificate 1[field.1.2.840.113635.100.6.2.6] and certificate leaf[field.1.2.840.113635.100.6.1.13] and certificate leaf[subject.OU] = "7JQGQ7CRH8"' \
            "$STAGED_SIBLING"
        /usr/sbin/spctl --assess --type execute --verbose=2 "$STAGED_SIBLING"
    else
        codesign --verify --deep --strict "$STAGED_SIBLING"
    fi

    # Swap with a backup, so a failed move never leaves no working app.
    APP_BACKUP=""
    if [[ -e "$APP_DST" ]]; then
        APP_BACKUP="$APP_DIR/.LUCID.app.backup-$$"
        rm -rf "$APP_BACKUP"
        mv "$APP_DST" "$APP_BACKUP"
    fi
    if ! mv "$STAGED_SIBLING" "$APP_DST"; then
        if [[ -n "$APP_BACKUP" ]] && ! mv "$APP_BACKUP" "$APP_DST"; then
            echo "ERROR: install failed and the previous LUCID.app could not be restored; it is at $APP_BACKUP" >&2
            exit 1
        fi
        echo "ERROR: could not move the new LUCID.app into place; the previous install is unchanged" >&2
        exit 1
    fi
    STAGED_SIBLING=""
    if [[ -n "$APP_BACKUP" ]]; then
        rm -rf "$APP_BACKUP" || echo "WARNING: could not remove the previous bundle at $APP_BACKUP" >&2
    fi
    echo "Installed: $APP_DST"
    print_intel_mac_note
    exit 0
fi

UNPACK="$TMP_DIR/unpack"
mkdir -p "$UNPACK" "$PREFIX/bin"
tar -C "$UNPACK" -xzf "$ARCHIVE_PATH"

BIN_SRC="$(find "$UNPACK" -type f -path '*/bin/lucidd' -print -quit)"
if [[ -z "$BIN_SRC" || ! -x "$BIN_SRC" ]]; then
    echo "ERROR: archive did not contain executable bin/lucidd" >&2
    exit 1
fi

if [[ -d "$PREFIX/bin/lucidd" ]]; then
    echo "ERROR: $PREFIX/bin/lucidd is a directory (or a link to one); remove it and re-run" >&2
    exit 1
fi
# Stage beside the installed binary (same filesystem, and never a noexec /tmp),
# and check the staged copy before it replaces anything.
STAGED_SIBLING="$PREFIX/bin/.lucidd.new-$$"
install -m 0755 "$BIN_SRC" "$STAGED_SIBLING"
if [[ "$(uname -s)" == "Darwin" ]]; then
    assert_macho_arch "$STAGED_SIBLING" "the downloaded lucidd"
    if [[ "${LUCID_INSTALL_ALLOW_UNSIGNED:-0}" != "1" ]]; then
        codesign --verify --strict \
            -R '=anchor apple generic and certificate 1[field.1.2.840.113635.100.6.2.6] and certificate leaf[field.1.2.840.113635.100.6.1.13] and certificate leaf[subject.OU] = "7JQGQ7CRH8"' \
            "$STAGED_SIBLING"
    fi
fi
if ! "$STAGED_SIBLING" --help >/dev/null; then
    echo "ERROR: the downloaded lucidd failed its --help smoke test; the installed binary is unchanged" >&2
    exit 1
fi
mv -f "$STAGED_SIBLING" "$PREFIX/bin/lucidd"
STAGED_SIBLING=""
echo "Installed: $PREFIX/bin/lucidd"
print_intel_mac_note

if [[ "$INSTALL_SYSTEMD" -eq 1 ]]; then
    UNIT_SRC="$(find "$UNPACK" -type f -path '*/systemd/lucidd-relay.service' -print -quit)"
    ENV_SRC="$(find "$UNPACK" -type f -path '*/config/infrastructure.env.example' -print -quit)"
    mkdir -p "$HOME/.config/systemd/user" "$HOME/.config/lucidd"
    chmod 700 "$HOME/.config/lucidd"
    if [[ -n "$UNIT_SRC" ]]; then
        UNIT_DST="$HOME/.config/systemd/user/lucidd-relay.service"
        sed "s|ExecStart=%h/bin/lucidd|ExecStart=${PREFIX}/bin/lucidd|" "$UNIT_SRC" > "$UNIT_DST"
        chmod 0644 "$UNIT_DST"
        echo "Installed unit: $UNIT_DST (ExecStart=${PREFIX}/bin/lucidd)"
    fi
    ENV_DST="$HOME/.config/lucidd/infrastructure.env"
    if [[ -n "$SETUP_RELAY_IP" ]]; then
        printf '# Configured by install-lucid.sh --setup-relay\nLUCIDD_EXTERNAL_ADDRESS=/ip4/%s/tcp/4001\nLUCIDD_LIBP2P_PORT=4001\n' "$SETUP_RELAY_IP" > "$ENV_DST"
        chmod 0600 "$ENV_DST"
        echo "Wrote relay config: $ENV_DST"
        echo "Next: open TCP 4001, then run:"
        echo "  systemctl --user daemon-reload && systemctl --user enable --now lucidd-relay.service"
    elif [[ -n "$ENV_SRC" && ! -f "$ENV_DST" ]]; then
        install -m 0600 "$ENV_SRC" "$ENV_DST"
        echo "Seeded template: $ENV_DST (edit before enabling service)"
    fi
fi
