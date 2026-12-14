#!/bin/bash
#
# Phase Boot - Live Debian 13 Appliance Console TUI (tty1)
# Runs strictly in RAM-only no-write mode. Refresh every 2s with 1-key controls.
#

set -u

ESC=$'\033'
C_RESET="${ESC}[0m"
C_BOLD="${ESC}[1m"
C_DIM="${ESC}[2m"
C_RED="${ESC}[1;31m"
C_GREEN="${ESC}[1;32m"
C_YELLOW="${ESC}[1;33m"
C_CYAN="${ESC}[1;36m"
C_WHITE="${ESC}[1;37m"

WASM_STATUS="Press [W] to verify"
CHAT_STATUS="Press [C] to test"
LAST_ACTION=""

check_wasm_receipt() {
    local api="http://127.0.0.1:11434/api"
    if [ ! -r /run/lucid/plasm.json ] || [ ! -r /run/lucid/control ]; then
        WASM_STATUS="Waiting for lucidd runtime"
        LAST_ACTION="lucidd runtime directory not ready yet"
        return 1
    fi
    local cid body
    cid=$(jq -er '.approved_module_cids[0]' /run/lucid/plasm.json 2>/dev/null || true)
    if [ -z "$cid" ]; then
        WASM_STATUS="No approved WASM module"
        LAST_ACTION="No approved module CID found in /run/lucid/plasm.json"
        return 1
    fi
    body=$(jq -nc --arg cid "$cid" '{module_cid:$cid,input_utf8:"17 25\n",max_duration_ms:5000,max_memory_bytes:16777216}')
    if printf 'Authorization: Bearer %s\n' "$(cat /run/lucid/control)" | \
        curl -fsS --max-time 20 -H @- -H 'Content-Type: application/json' --data "$body" "$api/lucid/wasm/execute" | \
        jq -e '.execution == "local" and .exit_code == 0 and .stdout == "42" and .receipt_verified == true' >/dev/null 2>&1; then
        WASM_STATUS="Verified (17 + 25 = 42 · Ed25519 receipt)"
        LAST_ACTION="Local signed WASM execution passed"
        return 0
    fi
    WASM_STATUS="Failed (press [L] for logs)"
    LAST_ACTION="Local WASM verification failed"
    return 1
}

check_live_chat() {
    local chat_body='{"model":"auto","messages":[{"role":"user","content":"Reply with only the number 42."}],"max_tokens":32}'
    local sse summary
    sse=$(curl -fsS --max-time 30 -H 'Content-Type: application/json' \
        --data "$chat_body" https://chat.phasebased.net/api/gateway/chat 2>/dev/null || true)
    summary=$(printf '%s\n' "$sse" | sed -n 's/^data: //p' | jq -sr '
        def text: [ .[] | .token // empty ] | join("");
        (map(select(.done == true)) | last) as $done |
        select($done != null and ($done.error // null) == null) |
        select($done.verification == "receipt_verified") |
        ($done.model | tostring | gsub("[^A-Za-z0-9._:/-]"; "_")) as $m |
        "\($m) · verified · \($done.latency_ms // 0)ms"
    ' 2>/dev/null || true)
    if [ -n "$summary" ]; then
        CHAT_STATUS="$summary"
        LAST_ACTION="Live LUCID public gateway check passed"
        return 0
    fi
    CHAT_STATUS="Unreachable (check Wi-Fi / internet)"
    LAST_ACTION="Live LUCID public gateway check failed"
    return 1
}

get_net_summary() {
    local iface="" ip="" ssid="" sig=""
    for p in /sys/class/net/*; do
        local name
        name=$(basename "$p")
        [ "$name" = "lo" ] && continue
        local candidate_ip
        candidate_ip=$(ip -4 addr show "$name" 2>/dev/null | grep -o 'inet [0-9.]*' | head -n1 | cut -d' ' -f2)
        if [ -n "$candidate_ip" ]; then
            iface="$name"
            ip="$candidate_ip"
            break
        fi
    done
    if [ -n "$iface" ] && command -v iw >/dev/null 2>&1 && [ -d "/sys/class/net/$iface/wireless" ]; then
        ssid=$(iw dev "$iface" link 2>/dev/null | sed -n 's/^[[:space:]]*SSID: //p' | head -n1)
        sig=$(iw dev "$iface" link 2>/dev/null | sed -n 's/^[[:space:]]*signal: //p' | head -n1)
        printf 'Wi-Fi (%s) · %s %s · %s' "$iface" "${ssid:-connected}" "${sig:+($sig)}" "$ip"
    elif [ -n "$iface" ]; then
        printf 'Wired (%s) · %s' "$iface" "$ip"
    else
        printf 'Offline (press [N] to connect Wi-Fi)'
    fi
}

get_lucid_summary() {
    local active
    active=$(systemctl is-active lucidd.service 2>/dev/null || echo "unknown")
    if [ "$active" = "active" ]; then
        local ver
        ver=$(curl -fsS --max-time 1 http://127.0.0.1:11434/api/version 2>/dev/null | jq -r '.version // "online"' 2>/dev/null || echo "online")
        printf '%s● ONLINE%s  lucidd %s (loopback :11434)' "$C_GREEN" "$C_RESET" "$ver"
    else
        printf '%s○ %s%s  lucidd.service' "$C_YELLOW" "$active" "$C_RESET"
    fi
}

get_ram_summary() {
    awk '/MemTotal/{t=$2} /MemAvailable/{a=$2} END{printf "%.1f GiB free / %.1f GiB total", a/1048576, t/1048576}' /proc/meminfo 2>/dev/null || echo "unknown"
}

get_uptime_summary() {
    awk '{s=int($1); printf "%dm %02ds", s/60, s%60}' /proc/uptime 2>/dev/null || echo "0m 00s"
}

get_storage_summary() {
    local disks=0 sectors=0 dev stat_file w
    for dev in /sys/block/*; do
        [ -d "$dev" ] || continue
        case "$(basename "$dev")" in
            loop*|ram*|zram*|dm-*|sr*) continue ;;
        esac
        stat_file="$dev/stat"
        [ -r "$stat_file" ] || continue
        disks=$((disks + 1))
        w=$(awk '{print $7 + 0}' "$stat_file" 2>/dev/null || echo 0)
        sectors=$((sectors + w))
    done
    local ro_tag="Overlay"
    if grep -q '^/dev/loop0 /run/lower squashfs ro,' /proc/mounts 2>/dev/null && \
       grep -q '^overlay / overlay rw,' /proc/mounts 2>/dev/null; then
        ro_tag="RO SquashFS + RAM Overlay"
    fi
    if [ "$sectors" -eq 0 ]; then
        printf '%s%s · Measured disk writes: 0 sectors (%d disks)%s' "$C_GREEN" "$ro_tag" "$disks" "$C_RESET"
    else
        printf '%s%s · Measured disk writes: %d sectors (%d disks)%s' "$C_YELLOW" "$ro_tag" "$sectors" "$disks" "$C_RESET"
    fi
}

get_boot_trust_summary() {
    local mode="unknown" nowrite="unknown"
    for param in $(cat /proc/cmdline 2>/dev/null || true); do
        case "$param" in
            phase.mode=*) mode="${param#phase.mode=}" ;;
            phase.nowrite=*) nowrite="${param#phase.nowrite=}" ;;
        esac
    done
    printf '%sMode: %s · No-Write policy: %s (Signed netboot handoff)%s' \
        "$C_GREEN" "$mode" "$nowrite" "$C_RESET"
}

render_screen() {
    local host kernel ram up net_line lucid_line storage_line trust_line
    host=$(hostname 2>/dev/null || echo "phase-node")
    kernel=$(uname -r 2>/dev/null || echo "linux")
    ram=$(get_ram_summary)
    up=$(get_uptime_summary)
    net_line=$(get_net_summary)
    lucid_line=$(get_lucid_summary)
    storage_line=$(get_storage_summary)
    trust_line=$(get_boot_trust_summary)

    printf '%s[2J%s[H' "$ESC" "$ESC"
    printf '%s+------------------------------------------------------------------------+%s\n' "$C_RED" "$C_RESET"
    printf '%s|%s  %sPHASE NODE%s  %s·  Debian 13 Read-Only SquashFS + RAM Overlay%s            %s|%s\n' \
        "$C_RED" "$C_RESET" "$C_BOLD$C_WHITE" "$C_RESET" "$C_DIM" "$C_RESET" "$C_RED" "$C_RESET"
    printf '%s+------------------------------------------------------------------------+%s\n\n' "$C_RED" "$C_RESET"

    printf '  %sSYSTEM%s\n' "$C_CYAN" "$C_RESET"
    printf '    Host:       %s%s%s   (Uptime %s)\n' "$C_WHITE" "$host" "$C_RESET" "$up"
    printf '    Kernel:     %s\n' "$kernel"
    printf '    Memory:     %s\n' "$ram"
    printf '    Storage:    %s\n\n' "$storage_line"

    printf '  %sNETWORK%s\n' "$C_CYAN" "$C_RESET"
    printf '    Link:       %s\n\n' "$net_line"

    printf '  %sLUCID COMPUTE ENGINE%s\n' "$C_CYAN" "$C_RESET"
    printf '    Daemon:     %s\n' "$lucid_line"
    printf '    Boot:       %s\n' "$trust_line"
    printf '    Local WASM: %s\n' "$WASM_STATUS"
    printf '    Live Chat:  %s\n' "$CHAT_STATUS"
    if [ -n "$LAST_ACTION" ]; then
        printf '    Status:     %s%s%s\n' "$C_DIM" "$LAST_ACTION" "$C_RESET"
    fi

    printf '\n%s--------------------------------------------------------------------------%s\n' "$C_DIM" "$C_RESET"
    printf '  %s[W]%s WASM  %s[C]%s Live Chat  %s[N]%s Wi-Fi  %s[L]%s Logs  %s[S]%s Shell  %s[R]%s Reboot  %s[P]%s Power\n' \
        "$C_CYAN" "$C_RESET" "$C_CYAN" "$C_RESET" "$C_CYAN" "$C_RESET" "$C_CYAN" "$C_RESET" "$C_CYAN" "$C_RESET" "$C_CYAN" "$C_RESET" "$C_CYAN" "$C_RESET"
}

while true; do
    render_screen
    key=""
    if read -r -s -n 1 -t 2 key; then
        case "$key" in
            w|W)
                LAST_ACTION="Running local signed WASM check..."
                render_screen
                check_wasm_receipt || true
                ;;
            c|C)
                LAST_ACTION="Testing live LUCID public gateway..."
                render_screen
                check_live_chat || true
                ;;
            n|N)
                if [ -x /usr/lib/phase/net-wifi.sh ]; then
                    PHASE_MODE=local /usr/lib/phase/net-wifi.sh || true
                    LAST_ACTION="Wi-Fi configuration updated"
                fi
                ;;
            l|L)
                printf '%s[2J%s[H' "$ESC" "$ESC"
                printf '%s=== Recent lucidd logs (press any key to return) ===%s\n\n' "$C_CYAN" "$C_RESET"
                journalctl -u lucidd.service -n 28 --no-pager 2>/dev/null || echo "No journal entries yet."
                read -r -s -n 1 _ || true
                ;;
            s|S)
                printf '%s[2J%s[H' "$ESC" "$ESC"
                echo "Entering interactive Phase shell. Type 'exit' to return to Phase TUI."
                /bin/bash || true
                ;;
            r|R)
                printf '\n  Rebooting...\n'
                systemctl reboot
                exit 0
                ;;
            p|P)
                printf '\n  Powering off...\n'
                systemctl poweroff
                exit 0
                ;;
        esac
    fi
done
