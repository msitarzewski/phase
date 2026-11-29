#!/usr/bin/env bash
# SPDX-License-Identifier: AGPL-3.0-or-later
# Stage the compiled `lucidd` binary at the exact Tauri externalBin sidecar path
# (`src-tauri/binaries/lucidd-<target-triple>[.exe]`).
set -euo pipefail

APP_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "$APP_DIR/../.." && pwd)"
TRIPLE="${2:-$(rustc -vV | awk '/^host:/ { print $2 }')}"
SUFFIX=""
if [[ "$TRIPLE" == *-windows-* ]]; then
    SUFFIX=".exe"
fi
DAEMON="${1:-$REPO_ROOT/target/release/lucidd$SUFFIX}"

if [[ ! -f "$DAEMON" || ! -x "$DAEMON" ]]; then
    echo "ERROR: lucidd binary not found or not executable at $DAEMON" >&2
    exit 1
fi

DEST_DIR="$APP_DIR/src-tauri/binaries"
mkdir -p "$DEST_DIR"
DEST="$DEST_DIR/lucidd-${TRIPLE}${SUFFIX}"
cp "$DAEMON" "$DEST"
chmod 0755 "$DEST"
echo "Staged sidecar: $DEST"
