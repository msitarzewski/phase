#!/bin/bash
# Delegates to the cross-platform Phase Boot USB burner (macOS + Linux).
exec "$(cd "$(dirname "$0")" && pwd)/write-usb.sh" "$@"
