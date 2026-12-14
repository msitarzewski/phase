#!/bin/sh
#
# Phase Boot - Wired Network Initialization
# Brings up wired Ethernet interfaces and obtains DHCP lease
#

set -e

# Configuration
MAX_RETRIES=3
RETRY_DELAY=5
DHCP_TIMEOUT=10
NETWORK_DIR=/tmp
LOG_FILE="$NETWORK_DIR/network.log"

# Logging
log() {
    echo "[NET-WIRED] $1"
    echo "$(date '+%H:%M:%S') [WIRED] $1" >> "$LOG_FILE"
}

warn() {
    echo "[NET-WIRED] WARNING: $1"
    echo "$(date '+%H:%M:%S') [WIRED] WARNING: $1" >> "$LOG_FILE"
}

error() {
    echo "[NET-WIRED] ERROR: $1"
    echo "$(date '+%H:%M:%S') [WIRED] ERROR: $1" >> "$LOG_FILE"
}

# Find wired interfaces
find_wired_interfaces() {
    # Look for eth* and en* interfaces (exclude loopback and wireless)
    for iface in /sys/class/net/*; do
        iface_name=$(basename "$iface")
        case "$iface_name" in
            eth*|en*)
                # Check it's not wireless
                if [ ! -d "/sys/class/net/$iface_name/wireless" ]; then
                    echo "$iface_name"
                fi
                ;;
        esac
    done
}

# Bring up interface
bring_up_interface() {
    iface=$1

    log "Bringing up interface: $iface"

    # Check if interface exists
    if [ ! -d "/sys/class/net/$iface" ]; then
        error "Interface $iface not found"
        return 1
    fi

    # Bring interface up
    ip link set "$iface" up || return 1
    sleep 1

    # Check link state
    state=$(cat "/sys/class/net/$iface/operstate" 2>/dev/null || echo "unknown")
    log "Interface $iface state: $state"

    if [ "$state" = "up" ] || [ "$state" = "unknown" ]; then
        return 0
    fi

    warn "Interface $iface not fully up (state: $state)"
    return 0  # Continue anyway, DHCP might work
}

# Request DHCP lease
request_dhcp() {
    iface=$1

    log "Requesting DHCP lease on $iface..."

    # Try udhcpc (busybox) first, then dhcpcd
    if command -v udhcpc >/dev/null 2>&1; then
        log "Using udhcpc"
        if udhcpc -i "$iface" -s /usr/share/udhcpc/default.script -t "$DHCP_TIMEOUT" -T 2 -n -q >/dev/null 2>&1; then
            log "DHCP successful via udhcpc"
            return 0
        fi
    fi

    if command -v dhcpcd >/dev/null 2>&1; then
        log "Using dhcpcd"
        if dhcpcd "$iface" --timeout "$DHCP_TIMEOUT" --waitip >/dev/null 2>&1; then
            log "DHCP successful via dhcpcd"
            return 0
        fi
    fi

    error "DHCP failed on $iface"
    return 1
}

# Get IP address
get_ip_address() {
    iface=$1
    ip -4 addr show "$iface" 2>/dev/null | grep -o 'inet [0-9.]*' | cut -d' ' -f2
}

# Authorize any connected Thunderbolt/USB4 devices (e.g., 10GbE PCIe adapters)
# when firmware security level is "user" and no boltd daemon runs in initramfs.
authorize_thunderbolt() {
    for auth in /sys/bus/thunderbolt/devices/*/authorized; do
        [ -w "$auth" ] || continue
        if [ "$(cat "$auth" 2>/dev/null || echo 1)" = "0" ]; then
            echo 1 > "$auth" 2>/dev/null || true
        fi
    done
}

# Main function
main() {
    case "${PHASE_MODE:-}" in local|internet) ;; *) return 1 ;; esac
    touch "$LOG_FILE"
    log "Starting wired network initialization"

    # Wait up to 8s for USB-Ethernet / Thunderbolt / USB4 PCIe NICs to enumerate.
    # Exits immediately on iteration 0 when a built-in or VirtIO NIC is already up.
    interfaces=""
    wait_i=0
    while [ "$wait_i" -lt 8 ]; do
        authorize_thunderbolt
        interfaces=$(find_wired_interfaces)
        [ -n "$interfaces" ] && break
        [ "$wait_i" -eq 0 ] && log "Waiting for wired / USB / Thunderbolt network interfaces..."
        sleep 1
        wait_i=$((wait_i + 1))
    done

    if [ -z "$interfaces" ]; then
        error "No wired network interfaces found"
        return 1
    fi

    log "Found wired interfaces: $interfaces"

    # Try each interface
    for iface in $interfaces; do
        log "Trying interface: $iface"

        # Retry loop
        attempt=1
        while [ $attempt -le $MAX_RETRIES ]; do
            log "Attempt $attempt of $MAX_RETRIES"

            if bring_up_interface "$iface"; then
                if request_dhcp "$iface"; then
                    ip=$(get_ip_address "$iface")
                    if [ -n "$ip" ]; then
                        log "SUCCESS: Interface $iface has a DHCP lease"

                        # A DHCP address is sufficient on an isolated LAN.
                        echo "up" > "$NETWORK_DIR/network.status"
                        echo "$iface" > "$NETWORK_DIR/network.interface"
                        echo "$ip" > "$NETWORK_DIR/network.ip"
                        return 0
                    fi
                fi
            fi

            attempt=$((attempt + 1))
            if [ $attempt -le $MAX_RETRIES ]; then
                log "Retrying in ${RETRY_DELAY}s..."
                sleep $RETRY_DELAY
            fi
        done

        warn "Failed on interface $iface after $MAX_RETRIES attempts"
    done

    error "All wired interfaces failed"
    echo "down" > "$NETWORK_DIR/network.status"
    return 1
}

case "$0" in */net-wired.sh|net-wired.sh) main "$@" ;; esac
