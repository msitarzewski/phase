#!/bin/sh
#
# Phase Boot - Interactive RAM-Only Wi-Fi Setup & Auto-Reconnect TUI
# Connects to WPA2/WPA3/Open Wi-Fi using wpa_supplicant + iw + udhcpc without
# ever writing credentials to persistent storage. Credentials stay strictly in
# RAM (/run/phase-wifi.conf, mode 0600) for seamless kexec handoff.
#

set -u

NETWORK_DIR=/tmp
LOG_FILE="$NETWORK_DIR/network.log"
WIFI_DIR="/run/phase-wifi"
WIFI_CONF="$WIFI_DIR/wpa.conf"
WPA_PID="/run/wpa_supplicant.pid"

# ANSI palette (Phase Sparkle Crimson + Graphite/Emerald)
ESC=$(printf '\033')
C_RESET="${ESC}[0m"
C_BOLD="${ESC}[1m"
C_DIM="${ESC}[2m"
C_RED="${ESC}[1;31m"
C_GREEN="${ESC}[1;32m"
C_YELLOW="${ESC}[1;33m"
C_CYAN="${ESC}[1;36m"
C_WHITE="${ESC}[1;37m"

log() {
    echo "$(date '+%H:%M:%S') [WIFI] $1" >> "$LOG_FILE" 2>/dev/null || true
}

unblock_rfkill() {
    for soft in /sys/class/rfkill/*/soft; do
        [ -w "$soft" ] || continue
        echo 0 > "$soft" 2>/dev/null || true
    done
}

find_wifi_interface() {
    for iface in /sys/class/net/*; do
        [ -d "$iface/wireless" ] || [ -d "$iface/phy80211" ] || continue
        basename "$iface"
        return 0
    done
    return 1
}

signal_bars() {
    dbm=$1
    # Strip decimal part if present (e.g. -54.00 -> -54)
    dbm=${dbm%%.*}
    case "$dbm" in ''|*[!0-9-]*) printf '[....]'; return ;; esac
    if [ "$dbm" -ge -55 ]; then
        printf '%s[####]%s' "$C_GREEN" "$C_RESET"
    elif [ "$dbm" -ge -68 ]; then
        printf '%s[###.]%s' "$C_GREEN" "$C_RESET"
    elif [ "$dbm" -ge -78 ]; then
        printf '%s[##..]%s' "$C_YELLOW" "$C_RESET"
    else
        printf '%s[#...]%s' "$C_RED" "$C_RESET"
    fi
}

get_ip_address() {
    ip -4 addr show "$1" 2>/dev/null | grep -o 'inet [0-9.]*' | head -n1 | cut -d' ' -f2
}

request_dhcp() {
    iface=$1
    if command -v udhcpc >/dev/null 2>&1; then
        udhcpc -i "$iface" -s /usr/share/udhcpc/default.script -n -q -t 10 -T 2 >/dev/null 2>&1 && return 0
    fi
    return 1
}

stop_wpa() {
    if [ -f "$WPA_PID" ]; then
        kill "$(cat "$WPA_PID" 2>/dev/null)" 2>/dev/null || true
        rm -f "$WPA_PID"
    fi
    pkill -x wpa_supplicant 2>/dev/null || true
    rm -rf /run/wpa_supplicant 2>/dev/null || true
}

escape_wpa_string() {
    printf '%s' "$1" | sed 's/\\/\\\\/g; s/"/\\"/g'
}

write_wifi_conf() {
    ssid=$1
    psk=$2
    mkdir -p "$WIFI_DIR"
    chmod 700 "$WIFI_DIR" 2>/dev/null || true
    umask 077
    esc_ssid=$(escape_wpa_string "$ssid")
    if [ -z "$psk" ]; then
        cat > "$WIFI_CONF" <<EOF
ctrl_interface=/run/wpa_supplicant
update_config=0
network={
    ssid="${esc_ssid}"
    key_mgmt=NONE
}
EOF
    else
        esc_psk=$(escape_wpa_string "$psk")
        cat > "$WIFI_CONF" <<EOF
ctrl_interface=/run/wpa_supplicant
update_config=0
network={
    ssid="${esc_ssid}"
    psk="${esc_psk}"
}
EOF
    fi
    chmod 600 "$WIFI_CONF"
}

connect_with_conf() {
    iface=$1
    label=$2
    stop_wpa
    ip link set "$iface" up 2>/dev/null || return 1
    mkdir -p /run/wpa_supplicant
    log "Starting wpa_supplicant on $iface ($label)"
    if ! /usr/sbin/wpa_supplicant -B -i "$iface" -c "$WIFI_CONF" -P "$WPA_PID" >/dev/null 2>&1; then
        log "wpa_supplicant failed to start on $iface"
        return 1
    fi

    i=0
    connected=0
    while [ "$i" -lt 20 ]; do
        if /usr/sbin/iw dev "$iface" link 2>/dev/null | grep -q "^Connected to "; then
            connected=1
            break
        fi
        sleep 1
        i=$((i + 1))
    done

    if [ "$connected" -ne 1 ]; then
        log "Timed out waiting for Wi-Fi association on $iface"
        stop_wpa
        return 1
    fi

    if request_dhcp "$iface"; then
        ip=$(get_ip_address "$iface")
        if [ -n "$ip" ]; then
            ssid_live=$(/usr/sbin/iw dev "$iface" link 2>/dev/null | sed -n 's/^[[:space:]]*SSID: //p' | head -n1)
            echo "up" > "$NETWORK_DIR/network.status"
            echo "$iface" > "$NETWORK_DIR/network.interface"
            echo "$ip" > "$NETWORK_DIR/network.ip"
            echo "${ssid_live:-$label}" > "$NETWORK_DIR/network.ssid"
            log "Wi-Fi connected on $iface ($ip)"
            return 0
        fi
    fi

    log "DHCP failed on Wi-Fi interface $iface"
    stop_wpa
    return 1
}

scan_networks() {
    iface=$1
    out_file=$2
    : > "$out_file"
    ip link set "$iface" up 2>/dev/null || return 1
    /usr/sbin/iw dev "$iface" scan 2>/dev/null | awk '
        /^BSS / {
            if (ssid != "" && !(ssid in seen)) {
                seen[ssid] = 1
                print sig "\t" sec "\t" ssid
            }
            sig = -99; sec = "OPEN"; ssid = ""
        }
        /signal:/ { sig = int($2) }
        /RSN:|WPA:/ { sec = "WPA2/3" }
        /SSID:/ {
            s = $0
            sub(/^[[:space:]]*SSID:[[:space:]]*/, "", s)
            if (s != "" && s !~ /\\x00/) ssid = s
        }
        END {
            if (ssid != "" && !(ssid in seen)) {
                print sig "\t" sec "\t" ssid
            }
        }
    ' | sort -rn | head -n 12 > "$out_file"
}

draw_wifi_header() {
    iface=$1
    printf '%s[2J%s[H' "$ESC" "$ESC"
    printf '%s+--------------------------------------------------------------------+%s\n' "$C_RED" "$C_RESET"
    printf '%s|%s  %sPHASE BOOT%s  %sWi-Fi Setup (RAM-Only · Credentials Never Saved)%s    %s|%s\n' \
        "$C_RED" "$C_RESET" "$C_BOLD$C_WHITE" "$C_RESET" "$C_DIM" "$C_RESET" "$C_RED" "$C_RESET"
    printf '%s+--------------------------------------------------------------------+%s\n' "$C_RED" "$C_RESET"
    printf '  Interface: %s%s%s   Mode: %sNo-Write RAM%s\n\n' "$C_CYAN" "$iface" "$C_RESET" "$C_GREEN" "$C_RESET"
}

read_secret_line() {
    prompt=$1
    printf '%s' "$prompt"
    stty -echo 2>/dev/null || true
    IFS= read -r secret_val || secret_val=""
    stty echo 2>/dev/null || true
    printf '\n'
    REPLY="$secret_val"
}

interactive_wifi_tui() {
    iface=$1
    scan_file="/tmp/wifi-scan.tsv"

    while true; do
        draw_wifi_header "$iface"
        printf '  %sScanning nearby Wi-Fi networks...%s\n' "$C_YELLOW" "$C_RESET"
        scan_networks "$iface" "$scan_file"

        draw_wifi_header "$iface"
        count=0
        if [ -s "$scan_file" ]; then
            printf '  %s#   Signal   Security   Network (SSID)%s\n' "$C_DIM" "$C_RESET"
            printf '  %s--------------------------------------------------------------%s\n' "$C_DIM" "$C_RESET"
            while IFS=$(printf '\t') read -r sig sec ssid; do
                count=$((count + 1))
                bars=$(signal_bars "$sig")
                printf '  %s%2d%s  %s   %-8s   %s%s%s\n' \
                    "$C_BOLD" "$count" "$C_RESET" "$bars" "$sec" "$C_WHITE" "$ssid" "$C_RESET"
            done < "$scan_file"
        else
            printf '  %sNo Wi-Fi networks found yet (radio may still be waking up).%s\n' "$C_YELLOW" "$C_RESET"
        fi

        printf '\n  %s[1-%d]%s Connect   %s[R]%s Rescan   %s[M]%s Manual SSID   %s[S]%s Skip to Shell\n\n' \
            "$C_CYAN" "${count:-0}" "$C_RESET" "$C_CYAN" "$C_RESET" "$C_CYAN" "$C_RESET" "$C_CYAN" "$C_RESET"
        printf '  Select option: '
        IFS= read -r choice || return 1
        case "$choice" in
            r|R) continue ;;
            s|S|q|Q) return 1 ;;
            m|M)
                printf '  Enter SSID: '
                IFS= read -r chosen_ssid || return 1
                [ -n "$chosen_ssid" ] || continue
                chosen_sec="WPA2/3"
                ;;
            ''|*[!0-9]*)
                printf '  %sInvalid choice.%s\n' "$C_RED" "$C_RESET"
                sleep 1
                continue
                ;;
            *)
                if [ "$choice" -lt 1 ] || [ "$choice" -gt "$count" ]; then
                    printf '  %sSelection out of range.%s\n' "$C_RED" "$C_RESET"
                    sleep 1
                    continue
                fi
                line=$(sed -n "${choice}p" "$scan_file")
                chosen_sec=$(printf '%s' "$line" | cut -f2)
                chosen_ssid=$(printf '%s' "$line" | cut -f3-)
                ;;
        esac

        chosen_psk=""
        if [ "$chosen_sec" != "OPEN" ]; then
            read_secret_line "  Passphrase for '${chosen_ssid}' (hidden, Enter if open): "
            chosen_psk="$REPLY"
        fi

        printf '\n  %sConnecting to %s and requesting DHCP...%s\n' "$C_YELLOW" "$chosen_ssid" "$C_RESET"
        write_wifi_conf "$chosen_ssid" "$chosen_psk"
        if connect_with_conf "$iface" "$chosen_ssid"; then
            # In Debian 13 (post-switch_root) or target initramfs, no further kexec
            # handoff is needed; scrub plaintext Wi-Fi credentials from RAM right away.
            if [ -f /etc/debian_version ] || [ -f /target.squashfs ]; then
                rm -f "$WIFI_CONF"
            fi
            ip=$(cat "$NETWORK_DIR/network.ip" 2>/dev/null || echo "")
            printf '  %s✓ Connected to %s (%s)%s\n' "$C_GREEN" "$chosen_ssid" "$ip" "$C_RESET"
            sleep 1
            return 0
        fi
        rm -f "$WIFI_CONF"
        printf '  %s✗ Connection failed (check passphrase or signal). Press Enter to retry...%s' "$C_RED" "$C_RESET"
        IFS= read -r _ || true
    done
}

main() {
    if grep -qw 'phase.mode=private' /proc/cmdline 2>/dev/null; then
        return 1
    fi
    case "${PHASE_MODE:-local}" in local|internet) ;; *) return 1 ;; esac
    [ -x /usr/sbin/wpa_supplicant ] && [ -x /usr/sbin/iw ] || return 1
    touch "$LOG_FILE" 2>/dev/null || true

    unblock_rfkill

    # Wait up to 5s for Wi-Fi firmware & driver to register wlan0.
    iface=""
    w=0
    while [ "$w" -lt 5 ]; do
        iface=$(find_wifi_interface || true)
        [ -n "$iface" ] && break
        sleep 1
        w=$((w + 1))
    done
    [ -n "$iface" ] || return 1

    # Seamless RAM-only kexec handoff: reconnect automatically without re-prompting.
    if [ -s "$WIFI_CONF" ]; then
        echo "[NET-WIFI] Reconnecting Wi-Fi on $iface from RAM handoff..."
        if connect_with_conf "$iface" "handoff"; then
            # Target initramfs passes /run into Debian 13; scrub plaintext config once associated.
            if [ -f /target.squashfs ]; then
                rm -f "$WIFI_CONF"
            fi
            return 0
        fi
        rm -f "$WIFI_CONF"
    fi

    # Never block headless automated QEMU demo runs waiting on interactive input.
    if [ "${PHASE_DEMO:-}" = "1" ] || [ ! -t 0 ] || grep -qw 'phase.demo=1' /proc/cmdline 2>/dev/null; then
        return 1
    fi

    interactive_wifi_tui "$iface"
}

main "$@"
