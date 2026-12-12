#!/bin/sh
#
# Phase Boot - Mode Handler
# Orchestrates boot based on phase.mode
#

set -e

# Reuse PID 1's verification and transport policy on manual retries. In
# particular, never hand off to cached or /tmp files without a signed manifest.
. /init
parse_cmdline || exit 1
[ "$PHASE_MODE" != private ] || { echo "Private mode is offline"; exit 1; }
retry=$(mktemp -d /run/phase-retry.XXXXXX) || exit 1
export BOOT_DIR=$retry/artifacts
boot_from_provider
