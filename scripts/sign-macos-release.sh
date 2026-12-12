#!/usr/bin/env bash
# SPDX-License-Identifier: AGPL-3.0-or-later
# Sign, notarize, staple, and verify macOS LUCID release artifacts using the
# maintainer's local macOS Keychain (zero Apple credentials ever enter GitHub).
# Handles Apple Silicon (aarch64-apple-darwin) and Intel (x86_64-apple-darwin)
# bundles, and refuses any Mach-O not built for the architecture its file
# name claims.
#
# Usage:
#   scripts/sign-macos-release.sh --from-release <tag> [--arch ARCH] [--dry-run] [--out-dir DIR] [--publish <tag>] [--repo OWNER/REPO]
#   scripts/sign-macos-release.sh --from-dir <dir>     [--arch ARCH] [--dry-run] [--out-dir DIR] [--publish <tag>] [--repo OWNER/REPO]
#
#   --arch ARCH   aarch64, x86_64, or all (default: $LUCID_MACOS_SIGN_ARCH, else all).
#                 "all" signs every macOS architecture present, so releases that
#                 predate Intel builds sign exactly as before.
#
# Required environment variables (store outside the repo, e.g. ~/.config/lucid/signing.env):
#   LUCID_APPLE_TEAM_ID           10-character Apple Team ID (used to select Developer ID Application in Keychain)
#                                 (or set LUCID_APPLE_SIGNING_IDENTITY directly)
#   LUCID_APPLE_NOTARY_PROFILE    notarytool Keychain profile name (required unless --dry-run)
#                                 Create once via:
#                                   xcrun notarytool store-credentials <profile> --apple-id <id> --team-id <team>
set -euo pipefail
export PATH="$PATH:/usr/sbin"

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "$SCRIPT_DIR/.." && pwd)"

FROM_RELEASE=""
FROM_DIR=""
OUT_DIR=""
PUBLISH_TAG=""
GH_REPO_OVERRIDE=""
DRY_RUN=0
ARCH_SELECTION="${LUCID_MACOS_SIGN_ARCH:-all}"

usage() {
    sed -n '3,/^set -euo pipefail$/p' "$0" | sed '$d' | sed 's/^# \{0,1\}//'
    exit "${1:-0}"
}

die() {
    echo "ERROR: $*" >&2
    exit 1
}

step() {
    printf '\n==> %s\n' "$*"
}

while [[ $# -gt 0 ]]; do
    case "$1" in
        --from-release)
            FROM_RELEASE="${2:?--from-release requires a tag (e.g. v0.2.0)}"
            shift 2
            ;;
        --from-release=*)
            FROM_RELEASE="${1#--from-release=}"
            shift
            ;;
        --from-dir)
            FROM_DIR="${2:?--from-dir requires a directory path}"
            shift 2
            ;;
        --from-dir=*)
            FROM_DIR="${1#--from-dir=}"
            shift
            ;;
        --out-dir)
            OUT_DIR="${2:?--out-dir requires a directory path}"
            shift 2
            ;;
        --out-dir=*)
            OUT_DIR="${1#--out-dir=}"
            shift
            ;;
        --publish)
            PUBLISH_TAG="${2:?--publish requires a release tag}"
            shift 2
            ;;
        --publish=*)
            PUBLISH_TAG="${1#--publish=}"
            shift
            ;;
        --repo)
            GH_REPO_OVERRIDE="${2:?--repo requires OWNER/REPO}"
            shift 2
            ;;
        --repo=*)
            GH_REPO_OVERRIDE="${1#--repo=}"
            shift
            ;;
        --arch)
            ARCH_SELECTION="${2:?--arch requires aarch64, x86_64, or all}"
            shift 2
            ;;
        --arch=*)
            ARCH_SELECTION="${1#--arch=}"
            shift
            ;;
        --dry-run)
            DRY_RUN=1
            shift
            ;;
        -h|--help)
            usage 0
            ;;
        *)
            die "unknown argument: $1 (see --help)"
            ;;
    esac
done

# Every macOS architecture LUCID ships, as Rust target-triple prefixes.
KNOWN_ARCHES=(aarch64 x86_64)
case "$ARCH_SELECTION" in
    all) SELECTED_ARCHES=("${KNOWN_ARCHES[@]}") ;;
    aarch64|x86_64) SELECTED_ARCHES=("$ARCH_SELECTION") ;;
    *) die "--arch must be aarch64, x86_64, or all (got: $ARCH_SELECTION)" ;;
esac

[[ "$(uname -s)" == "Darwin" ]] || die "sign-macos-release.sh must run on macOS"
if [[ -n "$FROM_RELEASE" && -n "$FROM_DIR" ]]; then
    die "pass only one of --from-release or --from-dir"
fi
if [[ -z "$FROM_RELEASE" && -z "$FROM_DIR" ]]; then
    die "must pass --from-release <tag> or --from-dir <dir>"
fi
if [[ "$DRY_RUN" -eq 1 && -n "$PUBLISH_TAG" ]]; then
    die "--dry-run cannot be combined with --publish"
fi
# Signed artifacts go back only to the release they were taken from.
if [[ -n "$FROM_RELEASE" && -n "$PUBLISH_TAG" && "$FROM_RELEASE" != "$PUBLISH_TAG" ]]; then
    die "--publish $PUBLISH_TAG must name the same release as --from-release $FROM_RELEASE"
fi

for cmd in codesign xcrun hdiutil ditto spctl shasum tar file security xattr lipo arch; do
    command -v "$cmd" >/dev/null 2>&1 || die "required macOS tool not found: $cmd"
done
if [[ -n "$FROM_RELEASE" || -n "$PUBLISH_TAG" ]]; then
    command -v gh >/dev/null 2>&1 || die "gh CLI is required for --from-release / --publish"
fi

resolve_repo() {
    if [[ -n "$GH_REPO_OVERRIDE" ]]; then
        printf '%s' "$GH_REPO_OVERRIDE"
        return 0
    fi
    (cd "$REPO_ROOT" && gh repo view --json nameWithOwner --jq .nameWithOwner) \
        || die "could not determine GitHub repository; pass --repo OWNER/REPO"
}

# Mach-O architecture name (as `lipo` and `arch` spell it) for a Rust arch.
lipo_arch_for() {
    case "$1" in
        aarch64) echo "arm64" ;;
        x86_64) echo "x86_64" ;;
        *) die "unknown macOS architecture: $1" ;;
    esac
}

# Architecture suffix Tauri gives the .dmg (LUCID_<version>_<suffix>.dmg).
dmg_arch_for() {
    case "$1" in
        aarch64) echo "aarch64" ;;
        x86_64) echo "x64" ;;
        *) die "unknown macOS architecture: $1" ;;
    esac
}

# A release version as it appears in asset names: semver core plus an optional
# dot-separated prerelease, so it can never carry a path separator or "..".
valid_version() {
    [[ "$1" =~ ^[0-9]+\.[0-9]+\.[0-9]+(-[0-9A-Za-z]+(\.[0-9A-Za-z]+)*)?$ ]]
}

# A tag names this version when it is v<version> or a prerelease of it
# (v0.2.0-rc46 ships 0.2.0 assets).
tag_matches_version() {
    local tag="${1#v}"
    [[ "$tag" == "$2" || "$tag" == "$2-"* ]]
}

# ── Preflight: signing identity & notarytool Keychain profile ─────────────────

IDENTITY="${LUCID_APPLE_SIGNING_IDENTITY:-}"
if [[ -z "$IDENTITY" ]]; then
    TEAM_ID="${LUCID_APPLE_TEAM_ID:-}"
    [[ -n "$TEAM_ID" ]] || die "set LUCID_APPLE_TEAM_ID (10-char Team ID) or LUCID_APPLE_SIGNING_IDENTITY"
    [[ "$TEAM_ID" =~ ^[A-Z0-9]{10}$ ]] || die "LUCID_APPLE_TEAM_ID must be a 10-character alphanumeric Apple Team ID"
    MATCHES="$(security find-identity -v -p codesigning | grep "Developer ID Application" | grep "($TEAM_ID)" || true)"
    MATCH_COUNT="$(printf '%s\n' "$MATCHES" | sed '/^$/d' | wc -l | tr -d ' ')"
    [[ "$MATCH_COUNT" -ge 1 ]] || die "no Developer ID Application certificate found in Keychain for Team ID $TEAM_ID"
    [[ "$MATCH_COUNT" -eq 1 ]] || die "multiple Developer ID Application certificates match Team ID $TEAM_ID; set LUCID_APPLE_SIGNING_IDENTITY explicitly"
    IDENTITY="$(printf '%s\n' "$MATCHES" | awk '{print $2}')"
fi

NOTARY_PROFILE="${LUCID_APPLE_NOTARY_PROFILE:-}"
if [[ "$DRY_RUN" -eq 0 ]]; then
    [[ -n "$NOTARY_PROFILE" ]] || die "set LUCID_APPLE_NOTARY_PROFILE (Keychain profile from xcrun notarytool store-credentials)"
    step "Preflight: verifying notarytool Keychain profile"
    NOTARY_CHECK=""
    if ! NOTARY_CHECK="$(xcrun notarytool history --keychain-profile "$NOTARY_PROFILE" 2>&1)"; then
        echo "$NOTARY_CHECK" | head -n 5 >&2
        case "$NOTARY_CHECK" in
            *agreement*|*Agreement*)
                die "Apple notary service rejected the request due to a pending App Store Connect agreement"
                ;;
            *)
                die "notarytool check failed for Keychain profile '$NOTARY_PROFILE'"
                ;;
        esac
    fi
fi

# ── Workspace setup ───────────────────────────────────────────────────────────

WORK="$(mktemp -d "${TMPDIR:-/tmp}/lucid-macos-sign.XXXXXX")"
trap 'rm -rf "$WORK"' EXIT

if [[ -z "$OUT_DIR" ]]; then
    label="${FROM_RELEASE:-$(date -u +%Y%m%dT%H%M%SZ)}"
    OUT_DIR="$REPO_ROOT/build/signed-macos/$label"
fi
mkdir -p "$OUT_DIR"

INPUT_DIR="$WORK/input"
mkdir -p "$INPUT_DIR"

GH_REPO=""
if [[ -n "$FROM_RELEASE" || -n "$PUBLISH_TAG" ]]; then
    GH_REPO="$(resolve_repo)"
fi

if [[ -n "$FROM_RELEASE" ]]; then
    step "Downloading macOS release artifacts (${SELECTED_ARCHES[*]}) for $FROM_RELEASE from $GH_REPO"
    DOWNLOAD_PATTERNS=(--pattern "SHA256SUMS.txt")
    for arch in "${SELECTED_ARCHES[@]}"; do
        DOWNLOAD_PATTERNS+=(
            --pattern "lucidd-*-${arch}-apple-darwin.tar.gz"
            --pattern "LUCID-*-${arch}-apple-darwin.zip"
        )
    done
    gh release download "$FROM_RELEASE" \
        --repo "$GH_REPO" \
        --dir "$INPUT_DIR" \
        "${DOWNLOAD_PATTERNS[@]}"

    [[ -f "$INPUT_DIR/SHA256SUMS.txt" ]] || die "SHA256SUMS.txt missing from release $FROM_RELEASE"

    step "Verifying downloaded artifact SHA-256 checksums"
    (
        cd "$INPUT_DIR"
        shopt -s nullglob
        for f in lucidd-*-apple-darwin.tar.gz LUCID-*-apple-darwin.zip; do
            expected="$(awk -v name="$f" '$2 == name { print $1; exit }' SHA256SUMS.txt)"
            [[ -n "$expected" ]] || die "no SHA256SUMS.txt entry for $f"
            actual="$(shasum -a 256 "$f" | awk '{print $1}')"
            [[ "$actual" == "$expected" ]] || die "checksum mismatch on downloaded $f"
            echo "  verified $f"
        done
    )
else
    [[ -d "$FROM_DIR" ]] || die "--from-dir directory does not exist: $FROM_DIR"
    for arch in "${SELECTED_ARCHES[@]}"; do
        cp "$FROM_DIR"/lucidd-*-"$arch"-apple-darwin.tar.gz "$INPUT_DIR/" 2>/dev/null || true
        cp "$FROM_DIR"/LUCID-*-"$arch"-apple-darwin.zip "$INPUT_DIR/" 2>/dev/null || true
    done
fi

# The one input file named like $1, or nothing; more than one is refused.
single_input() {
    local matches count
    matches="$(find "$INPUT_DIR" -maxdepth 1 -type f -name "$1")"
    count="$(printf '%s' "$matches" | grep -c . || true)"
    [[ "$count" -le 1 ]] || die "expected at most one $1 among the inputs, found $count"
    printf '%s' "$matches"
}

# Every input asset must carry the same valid version; it alone names the
# outputs (no output path is ever taken from release metadata).
RELEASE_VERSION=""
note_version() {
    local version="$1" name="$2"
    valid_version "$version" || die "$name does not carry a valid release version"
    if [[ -z "$RELEASE_VERSION" ]]; then
        RELEASE_VERSION="$version"
    elif [[ "$RELEASE_VERSION" != "$version" ]]; then
        die "inputs mix release versions $RELEASE_VERSION and $version ($name)"
    fi
}

for arch in "${SELECTED_ARCHES[@]}"; do
    triple="${arch}-apple-darwin"
    cli_input="$(single_input "lucidd-*-${triple}.tar.gz")"
    app_input="$(single_input "LUCID-*-${triple}.zip")"
    if [[ -n "$cli_input" ]]; then
        name="$(basename "$cli_input")"
        note_version "$(printf '%s' "$name" | sed -nE "s/^lucidd-(.+)-${triple}\.tar\.gz\$/\1/p")" "$name"
    fi
    if [[ -n "$app_input" ]]; then
        name="$(basename "$app_input")"
        note_version "$(printf '%s' "$name" | sed -nE "s/^LUCID-(.+)-${triple}\.zip\$/\1/p")" "$name"
    fi
done
[[ -n "$RELEASE_VERSION" ]] || die "no macOS artifacts (lucidd-*-<arch>-apple-darwin.tar.gz or LUCID-*-<arch>-apple-darwin.zip) found for: ${SELECTED_ARCHES[*]}"
for tag in "$FROM_RELEASE" "$PUBLISH_TAG"; do
    if [[ -n "$tag" ]] && ! tag_matches_version "$tag" "$RELEASE_VERSION"; then
        die "release tag $tag does not match the artifacts' version $RELEASE_VERSION"
    fi
done
echo "  release version: $RELEASE_VERSION"

# The .dmg is always written as LUCID_<version>_<arch>.dmg. Any .dmg name in
# the release metadata (or --from-dir) must be a plain file name, and the one
# for a selected architecture must be exactly that canonical name.
canonical_dmg_name() {
    printf 'LUCID_%s_%s.dmg' "$RELEASE_VERSION" "$(dmg_arch_for "$1")"
}

check_dmg_metadata() {
    local arch="$1" canonical suffix names name
    canonical="$(canonical_dmg_name "$arch")"
    suffix="_$(dmg_arch_for "$arch").dmg"
    if [[ -n "$FROM_RELEASE" ]]; then
        names="$(awk '{ n = $2; sub(/^\*/, "", n); print n }' "$INPUT_DIR/SHA256SUMS.txt")"
    else
        names="$(find "$FROM_DIR" -maxdepth 1 -name '*.dmg' -exec basename {} \;)"
    fi
    while IFS= read -r name; do
        [[ "$name" == *.dmg ]] || continue
        case "$name" in
            */*|*\\*|*..*) die "refusing unsafe .dmg name in release metadata: $name" ;;
        esac
        if [[ "$name" == *"$suffix" && "$name" != "$canonical" ]]; then
            die "release metadata names the $arch .dmg '$name', expected '$canonical'"
        fi
    done <<< "$names"
}

for arch in "${SELECTED_ARCHES[@]}"; do
    check_dmg_metadata "$arch"
done

# LUCID.app must hold both the desktop binary and its lucidd sidecar as
# regular, non-symlink executables built for this architecture, under real
# (non-symlink) Contents and Contents/MacOS directories.
require_app_layout() {
    local app="$1" lipo_arch="$2" path name
    for path in "$app" "$app/Contents" "$app/Contents/MacOS"; do
        [[ -d "$path" && ! -L "$path" ]] || die "${path#"$WORK"/} must be a real directory, not a symlink"
    done
    for name in lucid-desktop lucidd; do
        path="$app/Contents/MacOS/$name"
        [[ -f "$path" && ! -L "$path" && -x "$path" ]] \
            || die "LUCID.app must contain Contents/MacOS/$name as a regular, non-symlink executable"
        assert_macho_arch "$path" "$lipo_arch"
    done
    [[ -z "$(find "$app/Contents/MacOS" -mindepth 1 ! -type f | head -n 1)" ]] \
        || die "LUCID.app Contents/MacOS holds a symlink or other non-file entry"
}

# ── Signing & notarization helpers ────────────────────────────────────────────

sign_runtime() {
    codesign --force --options runtime --timestamp --sign "$IDENTITY" "$1"
}

check_signed() {
    local target="$1"
    local require_runtime="${2:-}"
    local info
    info="$(codesign -dvv "$target" 2>&1)" || die "$target is not signed"
    grep -q "Authority=Developer ID Application" <<<"$info" || die "$target is not signed with Developer ID Application"
    grep -q "^TeamIdentifier=7JQGQ7CRH8$" <<<"$info" || die "$target is not signed with pinned Team ID 7JQGQ7CRH8"
    grep -q "^Timestamp=" <<<"$info" || die "$target has no secure timestamp"
    if [[ "$require_runtime" == "runtime" ]]; then
        grep -q "flags=.*runtime" <<<"$info" || die "$target is missing hardened runtime"
    fi
}

# A Mach-O must be a thin binary for exactly the expected architecture, so an
# arm64 build is never signed and shipped under an x86_64 name (or the reverse).
assert_macho_arch() {
    local target="$1"
    local expected="$2"
    local archs
    archs="$(lipo -archs "$target" 2>/dev/null)" || die "$target is not a Mach-O binary"
    [[ "$archs" == "$expected" ]] || die "$target is built for '$archs', expected thin '$expected'"
}

notarize_artifact() {
    local artifact="$1"
    local json_out="$WORK/notary.json"
    rm -f "$json_out"
    xcrun notarytool submit "$artifact" \
        --keychain-profile "$NOTARY_PROFILE" \
        --wait --output-format json > "$json_out" || true
    local sub_id
    sub_id="$(sed -nE 's/.*"id" *: *"([^"]+)".*/\1/p' "$json_out" | head -n 1)"
    if ! grep -q '"status" *: *"Accepted"' "$json_out"; then
        echo "Notarization failed for $(basename "$artifact"):" >&2
        cat "$json_out" >&2
        if [[ -n "$sub_id" ]]; then
            xcrun notarytool log "$sub_id" --keychain-profile "$NOTARY_PROFILE" >&2 || true
        fi
        exit 1
    fi
    echo "  notarization accepted (submission $sub_id)"
}

SIGNED_ASSETS=()
# Space-delimited architecture lists (bash 3.2 has no associative arrays).
SIGNED_CLI_ARCHES=" "
SIGNED_APP_ARCHES=" "

sign_macos_arch() {
    local arch="$1"
    local triple="${arch}-apple-darwin"
    local lipo_arch
    lipo_arch="$(lipo_arch_for "$arch")"
    local arch_work="$WORK/$arch"
    mkdir -p "$arch_work"

    local cli_tarball app_zip
    cli_tarball="$(single_input "lucidd-${RELEASE_VERSION}-${triple}.tar.gz")"
    app_zip="$(single_input "LUCID-${RELEASE_VERSION}-${triple}.zip")"
    if [[ -z "$cli_tarball" && -z "$app_zip" ]]; then
        step "No $triple artifacts present; skipping"
        return 0
    fi

    # ── 1. Standalone CLI tarball (lucidd) ────────────────────────────────────

    if [[ -n "$cli_tarball" ]]; then
        local tar_basename cli_work cli_bin cli_root_dir
        tar_basename="$(basename "$cli_tarball")"
        step "Signing standalone macOS CLI ($tar_basename)"
        cli_work="$arch_work/cli"
        mkdir -p "$cli_work"
        tar -C "$cli_work" -xzf "$cli_tarball"
        cli_bin="$(find "$cli_work" -type f -path '*/bin/lucidd')"
        [[ -n "$cli_bin" ]] || die "bin/lucidd not found inside $tar_basename"
        [[ "$(printf '%s\n' "$cli_bin" | wc -l | tr -d ' ')" -eq 1 ]] || die "$tar_basename holds more than one bin/lucidd"
        [[ -x "$cli_bin" ]] || die "bin/lucidd inside $tar_basename is not executable"
        cli_root_dir="$(basename "$(dirname "$(dirname "$cli_bin")")")"
        assert_macho_arch "$cli_bin" "$lipo_arch"

        xattr -cr "$cli_bin" 2>/dev/null || true
        sign_runtime "$cli_bin"
        codesign --verify --strict --verbose=2 "$cli_bin"
        check_signed "$cli_bin" runtime
        if arch "-$lipo_arch" /usr/bin/true >/dev/null 2>&1; then
            arch "-$lipo_arch" "$cli_bin" --help >/dev/null
        else
            echo "  note: this Mac cannot run $lipo_arch binaries; skipped the lucidd --help smoke test"
        fi

        if [[ "$DRY_RUN" -eq 0 ]]; then
            step "Notarizing standalone $triple lucidd binary"
            local cli_notary_zip="$arch_work/lucidd-cli-notary.zip"
            ditto -c -k --keepParent "$cli_bin" "$cli_notary_zip"
            notarize_artifact "$cli_notary_zip"
        fi

        local signed_tar="$OUT_DIR/$tar_basename"
        COPYFILE_DISABLE=1 tar -C "$cli_work" -czf "$signed_tar" "$cli_root_dir"
        SIGNED_ASSETS+=("$signed_tar")
        SIGNED_CLI_ARCHES="$SIGNED_CLI_ARCHES$arch "
        echo "  wrote $signed_tar"
    fi

    # ── 2. LUCID.app (.zip) and .dmg ──────────────────────────────────────────

    if [[ -n "$app_zip" ]]; then
        local zip_basename app_work app_bundle candidate
        zip_basename="$(basename "$app_zip")"
        step "Signing LUCID.app from $zip_basename"
        app_work="$arch_work/app"
        mkdir -p "$app_work"
        ditto -x -k "$app_zip" "$app_work"
        app_bundle="$app_work/LUCID.app"
        require_app_layout "$app_bundle" "$lipo_arch"

        local app_version
        app_version="$(/usr/libexec/PlistBuddy -c 'Print :CFBundleShortVersionString' "$app_bundle/Contents/Info.plist" 2>/dev/null || true)"
        # Same rule as the desktop updater: the bundle declares the release
        # version, or its semver core when the bundle drops a prerelease tag.
        [[ "$app_version" == "$RELEASE_VERSION" || "$app_version" == "${RELEASE_VERSION%%-*}" ]] \
            || die "LUCID.app inside $zip_basename is version '$app_version', expected $RELEASE_VERSION"

        xattr -cr "$app_bundle" 2>/dev/null || true

        # Sign all nested Mach-O binaries inside-out before signing the outer .app
        # bundle, refusing any that is not built for this architecture.
        while IFS= read -r -d '' candidate; do
            if grep -q "Mach-O" <<<"$(file -b "$candidate")"; then
                assert_macho_arch "$candidate" "$lipo_arch"
                echo "  signing nested $lipo_arch Mach-O: ${candidate#"$app_bundle"/}"
                sign_runtime "$candidate"
            fi
        done < <(find "$app_bundle/Contents" -type f \( -perm -u+x -o -name '*.dylib' -o -name '*.so' \) -print0 | sort -z)

        sign_runtime "$app_bundle"

        step "Verifying LUCID.app signatures and hardened runtime"
        codesign --verify --deep --strict --verbose=2 "$app_bundle"
        check_signed "$app_bundle" runtime
        while IFS= read -r -d '' candidate; do
            if grep -q "Mach-O" <<<"$(file -b "$candidate")"; then
                check_signed "$candidate" runtime
            fi
        done < <(find "$app_bundle/Contents" -type f \( -perm -u+x -o -name '*.dylib' -o -name '*.so' \) -print0)

        if [[ "$DRY_RUN" -eq 0 ]]; then
            step "Notarizing and stapling $triple LUCID.app"
            local app_notary_zip="$arch_work/LUCID-app-notary.zip"
            ditto -c -k --sequesterRsrc --keepParent "$app_bundle" "$app_notary_zip"
            notarize_artifact "$app_notary_zip"
            xcrun stapler staple "$app_bundle"
            xcrun stapler validate "$app_bundle"
            spctl --assess --type execute --verbose=2 "$app_bundle"
        fi

        local signed_zip="$OUT_DIR/$zip_basename"
        rm -f "$signed_zip"
        ditto -c -k --sequesterRsrc --keepParent "$app_bundle" "$signed_zip"
        SIGNED_ASSETS+=("$signed_zip")
        echo "  wrote $signed_zip"

        # Build, sign, notarize, and staple the outermost .dmg, named only from
        # the validated version and architecture.
        local dmg_name
        dmg_name="$(canonical_dmg_name "$arch")"
        local signed_dmg="$OUT_DIR/$dmg_name"
        step "Creating and signing $dmg_name"
        local dmg_stage="$arch_work/dmg-stage"
        mkdir -p "$dmg_stage"
        ditto "$app_bundle" "$dmg_stage/LUCID.app"
        ln -s /Applications "$dmg_stage/Applications"
        rm -f "$signed_dmg"
        hdiutil create -volname "LUCID $app_version" -srcfolder "$dmg_stage" -ov -format UDZO "$signed_dmg" >/dev/null
        codesign --force --timestamp --sign "$IDENTITY" "$signed_dmg"
        check_signed "$signed_dmg"

        if [[ "$DRY_RUN" -eq 0 ]]; then
            step "Notarizing and stapling $dmg_name"
            notarize_artifact "$signed_dmg"
            xcrun stapler staple "$signed_dmg"
            xcrun stapler validate "$signed_dmg"
            spctl --assess --type open --context context:primary-signature --verbose=2 "$signed_dmg"
        fi

        SIGNED_ASSETS+=("$signed_dmg")
        SIGNED_APP_ARCHES="$SIGNED_APP_ARCHES$arch "
        echo "  wrote $signed_dmg"
    fi
}

for arch in "${SELECTED_ARCHES[@]}"; do
    sign_macos_arch "$arch"
done

# ── Checksums ─────────────────────────────────────────────────────────────────

step "Local macOS SHA-256 checksums"
(
    cd "$OUT_DIR"
    shasum -a 256 -- "${SIGNED_ASSETS[@]##*/}" | LC_ALL=C sort -k2 > SHA256SUMS.macos.txt
    cat SHA256SUMS.macos.txt
)

if [[ "$DRY_RUN" -eq 1 ]]; then
    step "Dry run complete (signed and verified locally; skipped notarization and publish)"
    exit 0
fi

# ── Optional publish back to GitHub Release + refresh SHA256SUMS.txt ──────────

if [[ -n "$PUBLISH_TAG" ]]; then
    EXISTING_META="$(gh release view "$PUBLISH_TAG" --repo "$GH_REPO" --json isDraft,isPrerelease --jq '[.isDraft, .isPrerelease] | @tsv')"
    IFS=$'\t' read -r EXISTING_IS_DRAFT EXISTING_IS_PRERELEASE <<< "$EXISTING_META"
    if [[ "$EXISTING_IS_DRAFT" != "true" && "$EXISTING_IS_PRERELEASE" != "true" ]]; then
        die "refusing to clobber already-published stable release $PUBLISH_TAG"
    fi
    if [[ "$EXISTING_IS_DRAFT" == "true" ]]; then
        # Publishing makes the draft public: every macOS architecture on it must
        # carry exactly one CLI tarball, one LUCID.app zip, and one .dmg, all
        # under this version's canonical names and all re-signed in this run,
        # so no ad-hoc-signed CI bundle ever goes out.
        RELEASE_ASSET_NAMES="$(gh release view "$PUBLISH_TAG" --repo "$GH_REPO" --json assets --jq '.assets[].name')"
        for arch in "${KNOWN_ARCHES[@]}"; do
            triple="${arch}-apple-darwin"
            dmg_suffix="_$(dmg_arch_for "$arch").dmg"
            cli_names=""
            app_names=""
            dmg_names=""
            while IFS= read -r asset_name; do
                case "$asset_name" in
                    lucidd-*-"$triple".tar.gz) cli_names="$cli_names$asset_name " ;;
                    LUCID-*-"$triple".zip) app_names="$app_names$asset_name " ;;
                    *"$dmg_suffix") dmg_names="$dmg_names$asset_name " ;;
                esac
            done <<< "$RELEASE_ASSET_NAMES"
            [[ -n "$cli_names$app_names$dmg_names" ]] || continue
            if [[ "$SIGNED_CLI_ARCHES" != *" $arch "* || "$SIGNED_APP_ARCHES" != *" $arch "* ]]; then
                die "refusing to publish draft release $PUBLISH_TAG unless both the $triple CLI tarball and Desktop LUCID.app were signed in this run"
            fi
            [[ "$cli_names" == "lucidd-${RELEASE_VERSION}-${triple}.tar.gz " ]] \
                || die "draft release $PUBLISH_TAG must carry exactly one lucidd-${RELEASE_VERSION}-${triple}.tar.gz (found: ${cli_names:-none})"
            [[ "$app_names" == "LUCID-${RELEASE_VERSION}-${triple}.zip " ]] \
                || die "draft release $PUBLISH_TAG must carry exactly one LUCID-${RELEASE_VERSION}-${triple}.zip (found: ${app_names:-none})"
            [[ "$dmg_names" == "$(canonical_dmg_name "$arch") " ]] \
                || die "draft release $PUBLISH_TAG must carry exactly one $(canonical_dmg_name "$arch") (found: ${dmg_names:-none})"
        done
    fi

    step "Uploading signed macOS artifacts to $GH_REPO release $PUBLISH_TAG"
    gh release upload "$PUBLISH_TAG" "${SIGNED_ASSETS[@]}" --repo "$GH_REPO" --clobber

    step "Regenerating SHA256SUMS.txt across all assets on $PUBLISH_TAG"
    ALL_ASSETS="$WORK/all-release-assets"
    mkdir -p "$ALL_ASSETS"
    gh release download "$PUBLISH_TAG" \
        --repo "$GH_REPO" \
        --dir "$ALL_ASSETS" \
        --pattern "*.tar.gz" \
        --pattern "*.zip" \
        --pattern "*.dmg" \
        --pattern "*.deb" \
        --pattern "*.exe"

    # What the release now serves must be byte-for-byte what was signed here,
    # before its SHA256SUMS.txt is refreshed or a draft goes public.
    step "Verifying published macOS assets against the locally signed SHA256SUMS.macos.txt"
    while read -r expected name; do
        [[ -n "$name" ]] || continue
        [[ -f "$ALL_ASSETS/$name" ]] || die "signed asset $name is missing from release $PUBLISH_TAG after upload"
        actual="$(shasum -a 256 "$ALL_ASSETS/$name" | awk '{print $1}')"
        [[ "$actual" == "$expected" ]] || die "release $PUBLISH_TAG serves a $name that differs from the one signed in this run"
        echo "  verified $name"
    done < "$OUT_DIR/SHA256SUMS.macos.txt"

    (
        cd "$ALL_ASSETS"
        shopt -s nullglob
        files=(*.tar.gz *.zip *.dmg *.deb *.exe)
        [[ ${#files[@]} -gt 0 ]] || die "no release assets found when regenerating SHA256SUMS.txt"
        LC_ALL=C shasum -a 256 -- "${files[@]}" | LC_ALL=C sort -k2 > SHA256SUMS.txt
        cat SHA256SUMS.txt
    )

    gh release upload "$PUBLISH_TAG" "$ALL_ASSETS/SHA256SUMS.txt" --repo "$GH_REPO" --clobber
    if [[ "$EXISTING_IS_DRAFT" == "true" ]]; then
        step "Publishing draft release $PUBLISH_TAG atomically after signing and checksums"
        gh release edit "$PUBLISH_TAG" --repo "$GH_REPO" --draft=false
    fi
    step "Published signed macOS artifacts and updated SHA256SUMS.txt on $PUBLISH_TAG"
    echo "  CLI signed for:[$SIGNED_CLI_ARCHES]  Desktop signed for:[$SIGNED_APP_ARCHES]"
else
    step "Done! Signed and notarized artifacts are in $OUT_DIR"
    echo "To publish them to a GitHub release and refresh SHA256SUMS.txt, re-run with --publish <tag>."
fi
