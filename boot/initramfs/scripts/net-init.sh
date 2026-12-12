#!/bin/sh
#
# Phase Boot - Network Mode Dispatcher
# Initializes network based on boot mode (Internet/Local/Private)
#

set -e

SCRIPTS_DIR="$(dirname "$0")"
LOG_FILE="/tmp/network.log"

# Logging
log() {
    echo "[NET-INIT] $1"
    echo "$(date '+%H:%M:%S') [INIT] $1" >> "$LOG_FILE"
}

warn() {
    echo "[NET-INIT] WARNING: $1"
    echo "$(date '+%H:%M:%S') [INIT] WARNING: $1" >> "$LOG_FILE"
}

error() {
    echo "[NET-INIT] ERROR: $1"
    echo "$(date '+%H:%M:%S') [INIT] ERROR: $1" >> "$LOG_FILE"
}

# Parse mode from kernel cmdline
get_phase_mode() {
    cmdline=$(cat /proc/cmdline 2>/dev/null || echo "")

    mode=private

    for param in $cmdline; do
        case "$param" in
            phase.mode=*)
                mode="${param#phase.mode=}"
                ;;
        esac
    done

    echo "$mode"
}

# Initialize network
init_network() {
    mode=$1

    log "Initializing network for mode: $mode"

    # Always try wired first
    log "Attempting wired network..."
    if "$SCRIPTS_DIR/net-wired.sh"; then
        log "Wired network successful"
        return 0
    fi

    log "Wired network failed"

    if [ -x "$SCRIPTS_DIR/net-wifi.sh" ] && "$SCRIPTS_DIR/net-wifi.sh"; then
        log "Wi-Fi network successful"
        return 0
    fi

    error "Network initialization failed"
    return 1
}

# Display network status
show_status() {
    echo ""
    echo "=== Network Status ==="

    if [ -f /tmp/network.status ] && [ "$(cat /tmp/network.status)" = "up" ]; then
        iface=$(cat /tmp/network.interface 2>/dev/null || echo "unknown")
        ip=$(cat /tmp/network.ip 2>/dev/null || echo "unknown")
        echo "Status:    UP"
        echo "Interface: $iface"
        echo "IP:        $ip"
    else
        echo "Status:    DOWN"
    fi

    echo "====================="
    echo ""
}

# Main
main() {
    mode=${PHASE_MODE:-$(get_phase_mode)}
    case "$mode" in local|internet) ;; *) return 1 ;; esac
    export PHASE_MODE="$mode"
    touch "$LOG_FILE"

    log "Detected phase mode: $mode"
    echo "Phase mode: $mode"

    # Bring up loopback first
    log "Bringing up loopback interface"
    ip link set lo up 2>/dev/null || true

    # Initialize network
    if init_network "$mode"; then
        show_status
        return 0
    else
        show_status
        warn "Continuing without network (some features unavailable)"
        return 1
    fi
}

# Run main
main "$@"
