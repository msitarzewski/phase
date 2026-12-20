#!/bin/bash
#
# Phase Boot - Live Debian 13 Appliance Console TUI (tty1)
# Runs strictly in RAM-only no-write mode. Refresh every 2s with 1-key controls.
# Every file this console writes lives under /run (tmpfs).
#
# PHASE_TUI_SOURCE_ONLY=1 loads the helpers without starting the console;
# boot/tests/tui-smoke.sh sources it that way on macOS bash 3.2 and Linux.
#

set -u

ESC=$'\033'
TAB=$'\t'
C_RESET="${ESC}[0m"
C_BOLD="${ESC}[1m"
C_DIM="${ESC}[2m"
C_RED="${ESC}[1;31m"
C_GREEN="${ESC}[1;32m"
C_YELLOW="${ESC}[1;33m"
C_CYAN="${ESC}[1;36m"
C_WHITE="${ESC}[1;37m"

# Fixed paths. The smoke test reassigns them after sourcing; nothing reads
# them from the environment.
BOOT_PROOF_FILE=/run/phase-boot-proof.json
CMDLINE_FILE=/proc/cmdline
SYS_BLOCK_DIR=/sys/block
MOUNTS_FILE=/proc/mounts
POWER_SUPPLY_DIR=/sys/class/power_supply
LUCID_RUN=/run/lucid
LUCID_USER=lucid
LUCID_API=http://127.0.0.1:11434
LUCID_API_TIMEOUT=10
PUBLIC_CHAT_URL=https://chat.phasebased.net/api/gateway/chat
# RAM-only Connected session: lucidd.service reads drop-ins from /run.
CONNECTED_DROPIN=/run/systemd/system/lucidd.service.d/connected.conf
# Root-owned contribution request merged by prepare-wasm.sh on lucidd start.
SESSION_DIR=/run/phase-session
CONTRIBUTE_FILE=/run/phase-session/contribute.json
TUI_RUN_DIR=/run/phase-tui

CONTRIB_MIN_BATTERY=30
# The public gateway accepts at most 36 messages and 32768 characters.
CHAT_MAX_MESSAGES=24
CHAT_MAX_CHARS=24000
CHAT_MAX_INPUT=4000
CHAT_MAX_TOKENS=1024
# Nearby discoverability is re-armed (lucidd bounds each arm to 120 s) only
# while the Nearby screen is open, and never past this many seconds.
PAIR_WINDOW_MAX=300
B58_ALPHABET=123456789ABCDEFGHJKLMNPQRSTUVWXYZabcdefghijkmnopqrstuvwxyz

WASM_STATUS="Press [W] to verify"
CHAT_STATUS="Press [C] to chat · [T] for a receipt check"
LAST_ACTION=""
# Multi-turn context stays in this process only, one history per target so a
# Trusted Circle conversation is never replayed to the Public Pool.
CHAT_HISTORY_PUBLIC='[]'
CHAT_HISTORY_LOCAL='[]'
SESSION_PEERS=0
SESSION_SHARING=0
SESSION_REFRESHED=-1000
PAIR_MUTUAL=false

# ---------------------------------------------------------------------------
# Pure helpers: no UI, no systemctl, no network. Covered by tui-smoke.sh.
# ---------------------------------------------------------------------------

cmdline_has() { # TOKEN -> exact whole-token match on the kernel command line
    tr -s ' \t' '\n\n' < "$CMDLINE_FILE" 2>/dev/null | grep -Fxq -- "$1"
}

cmdline_value() { # KEY -> last KEY=value on the kernel command line
    tr -s ' \t' '\n\n' < "$CMDLINE_FILE" 2>/dev/null |
        awk -v key="$1=" 'index($0, key) == 1 { value = substr($0, length(key) + 1) } END { print value }'
}

# Same rule as plasm's privacy detection: any phase.mode=private anywhere on
# the command line, or any phase.mode other than internet/local, fails closed
# to Private. A direct boot without phase.mode is not.
is_private_boot() {
    cmdline_has phase.mode=private && return 0
    case $(cmdline_value phase.mode) in
        ''|internet|local) return 1 ;;
    esac
    return 0
}

shell_unlock_required() { ! cmdline_has phase.dev=1; }
shell_unlock_phrase_ok() { [ "$1" = unlock-shell ]; }

BOOT_PROOF_JQ='
def safe($n): tostring | gsub("[^A-Za-z0-9._:+/=-]"; "_") | .[0:$n];
if length != 1 or (.[0] | type) != "object" then empty
else .[0] |
  if .verified == true
     and (.keyid | type == "string" and length > 0)
     and (.manifest_version | (type == "number" or type == "string"))
  then "verified\tVerified Ed25519 · gen \(.manifest_version | safe(20)) · key \(.keyid | sub("^sha256:"; "") | safe(16)) · time \(.time_source // "unknown" | safe(24))"
  elif .verified == false then "unverified\tUNVERIFIED (boot-proof.json reports verified=false)"
  else "unverified\tUnverified (boot-proof.json incomplete)"
  end
end'

# One line describing /run/phase-boot-proof.json, written by PID 1 after it
# verified the boot manifest. Returns 0 only for a complete verified proof.
boot_proof_summary() { # [FILE]
    local file=${1:-$BOOT_PROOF_FILE} line
    if [ ! -e "$file" ] && [ ! -L "$file" ]; then
        printf 'Unverified / Direct boot (no boot-proof.json)'
        return 1
    fi
    if [ -L "$file" ] || [ ! -f "$file" ]; then
        printf 'Unverified (boot-proof.json is not a regular file)'
        return 1
    fi
    line=$(jq -rs "$BOOT_PROOF_JQ" < "$file" 2>/dev/null) || line=""
    case $line in
        *"
"*) ;;
        verified"$TAB"*) printf '%s' "${line#verified"$TAB"}"; return 0 ;;
        unverified"$TAB"*) printf '%s' "${line#unverified"$TAB"}"; return 1 ;;
    esac
    printf 'Unverified (boot-proof.json unreadable)'
    return 1
}

boot_proof_details() { # [FILE] -> "mode · channel · arch · kernel … · initramfs …"
    local file=${1:-$BOOT_PROOF_FILE}
    [ -f "$file" ] && [ ! -L "$file" ] || return 1
    jq -rs '
        def safe($n): tostring | gsub("[^A-Za-z0-9._:+/=-]"; "_") | .[0:$n];
        select(length == 1 and (.[0] | type) == "object") | .[0]
        | select(.verified == true and (.keyid | type == "string" and length > 0)
                 and (.manifest_version | (type == "number" or type == "string"))) |
        "\(.mode // "?" | safe(12)) · \(.channel // "?" | safe(12)) · \(.arch // "?" | safe(12)) · kernel \(.kernel_sha256 // "?" | safe(12)) · initramfs \(.initramfs_sha256 // "?" | safe(12))"
    ' < "$file" 2>/dev/null | grep . || return 1
}

disk_write_totals() { # [SYS_BLOCK_DIR] -> "<sectors written> <physical disks>"
    local dir=${1:-$SYS_BLOCK_DIR} dev name w sectors=0 disks=0
    for dev in "$dir"/*; do
        [ -r "$dev/stat" ] || continue
        name=${dev##*/}
        # Virtual and stacked devices would hide or double count the media.
        case $name in loop*|ram*|zram*|dm-*|md*|nbd*|sr*) continue ;; esac
        w=$(awk 'NR == 1 { print ($7 ~ /^[0-9]+$/) ? $7 : 0 }' "$dev/stat" 2>/dev/null)
        disks=$((disks + 1))
        sectors=$((sectors + ${w:-0}))
    done
    printf '%s %s\n' "$sectors" "$disks"
}

overlay_is_ram_only() { # [MOUNTS] -> 0 for RO SquashFS lower + tmpfs upper
    local mounts=${1:-$MOUNTS_FILE}
    grep -q '^/dev/loop[0-9]* /run/lower squashfs ro,' "$mounts" 2>/dev/null &&
        grep -q '^tmpfs /run tmpfs rw,' "$mounts" 2>/dev/null &&
        grep -q '^overlay / overlay rw,.*lowerdir=/run/lower,upperdir=/run/upper,workdir=/run/work' "$mounts" 2>/dev/null
}

power_status() { # [POWER_SUPPLY_DIR] -> "ac", "battery <lowest %>" or "none"
    local dir=${1:-$POWER_SUPPLY_DIR} supply type cap state ac=0 bat=""
    for supply in "$dir"/*; do
        [ -r "$supply/type" ] || continue
        type=$(cat "$supply/type" 2>/dev/null)
        case $type in
            Mains|USB|USB_*)
                [ "$(cat "$supply/online" 2>/dev/null)" = 1 ] && ac=1 ;;
            Battery)
                # Mouse and keyboard batteries report scope=Device.
                [ "$(cat "$supply/scope" 2>/dev/null)" = Device ] && continue
                state=$(cat "$supply/status" 2>/dev/null)
                case $state in Charging|Full) ac=1 ;; esac
                cap=$(cat "$supply/capacity" 2>/dev/null)
                case $cap in
                    ''|*[!0-9]*) ;;
                    *) if [ -z "$bat" ] || [ "$cap" -lt "$bat" ]; then bat=$cap; fi ;;
                esac ;;
        esac
    done
    if [ "$ac" = 1 ]; then
        echo ac
    elif [ -n "$bat" ]; then
        echo "battery $bat"
    else
        echo none
    fi
}

contribution_power_check() { # [DIR] -> 0 AC/mains, 1 battery below minimum, 2 battery ok
    local status
    status=$(power_status "$@")
    case $status in
        battery\ *)
            [ "${status#battery }" -ge "$CONTRIB_MIN_BATTERY" ] && return 2
            return 1 ;;
    esac
    return 0
}

contribution_preflight() { # PRIVATE(0|1) CONNECTED(0|1) PEERS POWER_RC -> reason
    if [ "$1" = 1 ]; then
        printf 'Private boot: contribution is never available.'
        return 1
    fi
    if [ "$2" != 1 ]; then
        printf 'Join a Trusted Circle first ([J]). The Public Pool never receives WASM work from this node.'
        return 1
    fi
    if [ "$3" -lt 1 ]; then
        printf 'No Trusted Circle peer is enrolled yet: pair one with [J].'
        return 1
    fi
    case $4 in
        1) printf 'Battery below %s%%: connect AC power first.' "$CONTRIB_MIN_BATTERY"; return 1 ;;
        2) printf 'Running on battery: contribution drains it faster.'; return 0 ;;
    esac
    printf 'Ready.'
}

peer_count_label() {
    if [ "$1" = 1 ]; then printf '1 peer'; else printf '%s peers' "$1"; fi
}

session_mode_label() { # CONNECTED(0|1) PEERS CONTRIBUTING(0|1) SHARING(0|1)
    if [ "$1" != 1 ]; then
        printf 'Private / Local-Only'
    elif [ "$3" = 1 ] && [ "$4" = 1 ]; then
        printf 'Contributor (Trusted Circle WASM: ACTIVE)'
    elif [ "$3" = 1 ]; then
        printf 'Contributor (Trusted Circle WASM: OFF)'
    else
        printf 'Connected (Trusted Circle: %s)' "$(peer_count_label "$2")"
    fi
}

base58_decode_hex() { # BASE58 (Bitcoin alphabet) -> lowercase hex bytes
    local s=$1 i j c prefix carry hex n=0 zeros=0 out=""
    local -a b
    [ -n "$s" ] && [ ${#s} -le 128 ] || return 1
    while [ "${s:zeros:1}" = 1 ]; do zeros=$((zeros + 1)); done
    for ((i = 0; i < ${#s}; i++)); do
        c=${s:i:1}
        case $B58_ALPHABET in *"$c"*) ;; *) return 1 ;; esac
        prefix=${B58_ALPHABET%%"$c"*}
        carry=${#prefix}
        for ((j = 0; j < n; j++)); do
            carry=$((b[j] * 58 + carry))
            b[j]=$((carry & 255))
            carry=$((carry >> 8))
        done
        while [ "$carry" -gt 0 ]; do
            b[n]=$((carry & 255))
            n=$((n + 1))
            carry=$((carry >> 8))
        done
    done
    for ((i = 0; i < zeros; i++)); do out="${out}00"; done
    for ((j = n - 1; j >= 0; j--)); do
        printf -v hex '%02x' "${b[j]}"
        out=$out$hex
    done
    printf '%s' "$out"
}

# libp2p Ed25519 PeerId: identity multihash (00 24) of the protobuf public key
# (08 01 12 20 + 32 bytes). plasm's circle_submitters wants those 32 bytes.
peer_id_to_ed25519_hex() {
    local hex
    [ ${#1} -le 64 ] || return 1
    hex=$(base58_decode_hex "$1") || return 1
    case $hex in 002408011220*) ;; *) return 1 ;; esac
    [ ${#hex} -eq 76 ] || return 1
    printf '%s' "${hex#002408011220}"
}

peer_short() { # PEER_ID -> abbreviated for display
    if [ ${#1} -gt 18 ]; then printf '%s…%s' "${1:0:8}" "${1:${#1}-6}"; else printf '%s' "$1"; fi
}

contribute_request_json() { # HEX_KEY... -> contribution request for prepare-wasm.sh
    printf '%s\n' "$@" | jq -Rsc '
        split("\n") | map(select(test("\\A[0-9a-f]{64}\\z"))) | unique
        | if length > 0 and length <= 128 then {share_wasm: true, circle_submitters: .}
          else error("no Trusted Circle keys") end'
}

connected_dropin_text() { # PHASE_MODE [SCOPE=lan|full] -> drop-in for one Connected session
    local mode=${1:-} scope=${2:-}
    case $mode in
        ''|internet)
            [ -n "$scope" ] || scope=full ;;
        local)
            [ -n "$scope" ] || scope=lan ;;
        *) return 1 ;;
    esac
    case $scope in
        full|lan) ;;
        *) return 1 ;;
    esac
    cat <<'EOF'
# Written by phase-console-tui.sh ([J] Join Trusted Circle) for one RAM-only
# Connected session. /run is tmpfs: this drop-in and the identity, pairings and
# grants in /run/lucid vanish at power-off or on [J] -> Disconnect.
# lucidd stays --mode consume-only and never registers in public rendezvous;
# Trusted Circle WASM contribution stays OFF until [A].
[Service]
EOF
    if [ "$scope" = lan ]; then
        cat <<'EOF'
# LAN-focused session: disables default Internet bootstrap and relay circuits
# (mDNS discovery for nearby SAS pairing only; spoken codes will not reach the
# public DHT).
Environment="LUCID_NETWORK=--no-default-bootstrap --no-bootstrap-relays"
EOF
    else
        cat <<'EOF'
# LUCID Desktop networking defaults: foundation bootstrap, relay circuits and
# LAN mDNS discovery, so spoken codes and nearby (SAS) pairing can work.
Environment=LUCID_NETWORK=
EOF
    fi
}

nearby_local_label() { # NearbyPeers JSON -> sanitized local_label (empty if absent)
    printf '%s' "$1" | jq -r '(.local_label // empty) | tostring | gsub("[^ -~·]"; "") | .[0:60]' 2>/dev/null
}

valid_spoken_code() { # lucidd normalizes and strictly parses; this only bounds input
    [ ${#1} -ge 3 ] && [ ${#1} -le 64 ] || return 1
    case $1 in *[!A-Za-z0-9\ -]*) return 1 ;; esac
    return 0
}

format_sas() { # 6 digits -> "123 456"
    case $1 in
        [0-9][0-9][0-9][0-9][0-9][0-9]) printf '%s %s' "${1%???}" "${1#???}" ;;
        *) return 1 ;;
    esac
}

pair_session_line() { # PairSessionInfo JSON -> one sanitized status line
    printf '%s' "$1" | jq -r '
        def clean: tostring | gsub("[^ -~·]"; "") | .[0:120];
        "\(.state // "unknown" | clean) · \(.message // "" | clean)"
        + (if (.peer_label // null) != null then " · \(.peer_label | clean)" else "" end)' 2>/dev/null
}

# Direction of a completed pairing from this node's side. lucidd's pairing
# (crates/lucidd/src/pairing.rs): the spoken-code inviter and the nearby (SAS)
# initiator always issue a grant; the other side issues one back only when
# mutual is granted. A grant held lets this node use the issuer (outbound); a
# grant issued lets the peer use this node and, once [A] is on, submit WASM
# (inbound).
pair_direction() { # PairSessionInfo JSON -> mutual|outbound|inbound|unknown
    local dir
    dir=$(printf '%s' "$1" | jq -r '
        if .mutual_granted == true then "mutual"
        elif [.mode, .role] == ["pake", "initiator"] or [.mode, .role] == ["sas", "responder"] then "outbound"
        elif [.mode, .role] == ["pake", "responder"] or [.mode, .role] == ["sas", "initiator"] then "inbound"
        else "unknown" end' 2>/dev/null)
    printf '%s' "${dir:-unknown}"
}

peer_direction_of() { # PEER_ID [FILE] -> last recorded direction, "unknown" when none
    local dir
    dir=$(awk -v peer="$1" '$1 == peer { dir = $2 } END { print dir }' "${2:-$TUI_RUN_DIR/peer-directions}" 2>/dev/null)
    printf '%s' "${dir:-unknown}"
}

nearby_unavailable_reason() {
    case $1 in
        outbound_only) printf 'lucidd is outbound-only, so LAN discovery is off. Start a Connected session; /etc/phase/lucid.env must not force --outbound-only.' ;;
        tor_mode) printf 'Tor mode never uses nearby discovery.' ;;
        *) printf 'Nearby discovery is unavailable.' ;;
    esac
}

now_ms() {
    local t
    if [ -n "${EPOCHREALTIME:-}" ]; then
        t=${EPOCHREALTIME/[.,]/}
        printf '%s' "${t:0:${#t}-3}"
        return
    fi
    t=$(date +%s%3N 2>/dev/null)
    case $t in ''|*[!0-9]*) t=$(($(date +%s) * 1000)) ;; esac
    printf '%s' "$t"
}

# --- Chat: request bodies, history and SSE parsing -------------------------

chat_history_append() { # HISTORY ROLE CONTENT -> HISTORY (content never in argv)
    { printf '%s\n' "$1"; printf '%s' "$3" | jq -Rs .; } |
        jq -sc --arg role "$2" '.[0] + [{role: $role, content: .[1]}]'
}

chat_history_trim() { # HISTORY -> newest messages within the gateway limits
    printf '%s' "$1" | jq -c --argjson max_messages "$CHAT_MAX_MESSAGES" --argjson max_chars "$CHAT_MAX_CHARS" '
        def total: map(.content | length) | add // 0;
        until((length <= $max_messages and total <= $max_chars) or length <= 1; .[1:])'
}

chat_request_body() { # TARGET(public|local) HISTORY [MAX_TOKENS]
    local max=${3:-$CHAT_MAX_TOKENS}
    case $1 in
        public) printf '%s' "$2" | jq -c --argjson max "$max" '{model: "auto", messages: ., max_tokens: $max}' ;;
        local) printf '%s' "$2" | jq -c --argjson max "$max" '{model: "auto", messages: ., max_tokens: $max, stream: true, store: false}' ;;
        *) return 1 ;;
    esac
}

# SSE "data:" frames from the public gateway ({"token"} … {"done":true}) and
# from lucidd's OpenAI surface (choices[0].delta.content … [DONE]).
SSE_FRAMES_JQ='sub("\r$"; "") | select(startswith("data:")) | .[5:] | sub("^ "; "")
    | select(. != "[DONE]") | (try fromjson catch empty) | objects'
# Model output may carry terminal escapes: keep only newline, tab and text.
SSE_TEXT_JQ='(try (.token // .choices[0].delta.content) catch null) | strings
    | gsub("[\\x00-\\x08\\x0b-\\x1f\\x7f]|[\\x{80}-\\x{9f}]"; "")'
SSE_FOOTER_JQ='
def clean: tostring | gsub("[^ -~]"; "") | .[0:160];
def safe: tostring | gsub("[^A-Za-z0-9._:/@+-]"; "_") | .[0:64];
def message: if type == "object" then (.message // "request failed") else . end | clean;
[inputs] as $lines
| [$lines[] | '"$SSE_FRAMES_JQ"'] as $f
| ($f | map(select(.done == true)) | last) as $done
| ($f | map(select((try .choices[0].finish_reason catch null) != null)) | last) as $fin
| ($f | map(select(has("error") and .done != true)) | last) as $err
| ($lines | join("\n") | try fromjson catch null) as $body
| if $done != null and ($done.error // null) != null then "error\t\($done.error | message)"
  elif $err != null then "error\t\($err.error | message)"
  elif $done == null and $fin == null then
    if ($body | type) == "object" and ($body.error // null) != null then "error\t\($body.error | message)"
    else "error\tstream ended before a receipt" end
  else
    ((($done // $fin).model) // "unknown" | safe) as $model
    | (if $done != null then ($done.verification // "unverified")
       else ($fin.x_lucid_verification
             // (if ($fin.x_lucid_receipt_verified == true or $fin.x_lucid_receipt_verified == "true")
                 then "receipt_verified" else "unverified" end))
       end | safe | gsub("-"; "_")) as $verification
    | (if ($done.latency_ms | type) == "number" then ($done.latency_ms | floor) else $elapsed end) as $latency
    | "ok\t\($model) · \($verification) · \($latency)ms"
  end'

sse_render_tokens() { # stdin SSE -> tokens on stdout as they arrive
    jq --unbuffered -Rrj "$SSE_FRAMES_JQ | $SSE_TEXT_JQ"
}

sse_assistant_text() { # FILE -> full assistant reply
    jq -Rrj "$SSE_FRAMES_JQ | $SSE_TEXT_JQ" < "$1" 2>/dev/null
}

sse_receipt_footer() { # FILE ELAPSED_MS -> "model · verification · Nms" (0) or error (1)
    local file=$1 elapsed=${2:-0} line
    case $elapsed in ''|*[!0-9]*) elapsed=0 ;; esac
    line=$(jq -nRr --argjson elapsed "$elapsed" "$SSE_FOOTER_JQ" < "$file" 2>/dev/null) || line=""
    case $line in
        ok"$TAB"*) printf '%s' "${line#ok"$TAB"}"; return 0 ;;
        error"$TAB"*) printf '%s' "${line#error"$TAB"}"; return 1 ;;
    esac
    printf 'unreadable response'
    return 1
}

footer_is_receipt_verified() { case $1 in *" · receipt_verified · "*) return 0 ;; esac; return 1; }

reply_has_42() { printf '%s' "$1" | grep -Eq '(^|[^0-9])42([^0-9]|$)'; }

response_route() { # CURL_HEADER_FILE -> sanitized x-lucid-routed-via value
    tr -d '\r' < "$1" 2>/dev/null |
        awk 'tolower($0) ~ /^x-lucid-routed-via:/ { sub(/^[^:]*:[ \t]*/, ""); value = $0 } END { print value }' |
        LC_ALL=C tr -cd 'A-Za-z0-9._-'
}

# ---------------------------------------------------------------------------
# lucidd and system access
# ---------------------------------------------------------------------------

# /run/lucid belongs to the lucid user. Root never opens, writes or chowns a
# path there: a symlink planted by a compromised lucidd would otherwise become
# a root read or write. Everything there goes through the lucid user instead.
as_lucid() { setpriv --reuid="$LUCID_USER" --regid="$LUCID_USER" --clear-groups -- "$@"; }

# Ctrl-C must not cut a systemd transition in half (drop-in written but not
# loaded, or lucidd stopped but not started again).
critical_begin() { trap '' INT; }
critical_end() { trap ':' INT; }

tui_tmp_file() { # private RAM scratch file, removed by the caller
    if [ ! -d "$TUI_RUN_DIR" ]; then
        (umask 077 && mkdir -p "$TUI_RUN_DIR") || return 1
    fi
    (umask 077 && mktemp "$TUI_RUN_DIR/tmp.XXXXXXXX")
}

# Authenticated loopback control API. The bearer token goes through stdin
# (-H @-) and any body through a private RAM file, so neither the token nor a
# spoken pairing code ever appears in a process argument list.
lucid_api() { # METHOD PATH [JSON_BODY]
    local method=$1 path=$2 body=${3-} bodyfile="" rc token
    token=$(as_lucid cat -- "$LUCID_RUN/control" 2>/dev/null) && [ -n "$token" ] || return 1
    if [ -n "$body" ]; then
        bodyfile=$(tui_tmp_file) || return 1
        printf '%s' "$body" > "$bodyfile"
        set -- -H 'Content-Type: application/json' --data-binary "@$bodyfile"
    else
        set --
    fi
    printf 'Authorization: Bearer %s\n' "$token" |
        curl -sS --max-time "$LUCID_API_TIMEOUT" -H @- -X "$method" "$@" "$LUCID_API$path" 2>/dev/null
    rc=$?
    [ -z "$bodyfile" ] || rm -f "$bodyfile"
    return $rc
}

record_peer_direction() { # PEER_ID DIRECTION -> remembered for [A] in this RAM session
    case $1 in ''|*[!1-9A-HJ-NP-Za-km-z]*) return 1 ;; esac
    case $2 in mutual|outbound|inbound) ;; *) return 1 ;; esac
    (umask 077 && mkdir -p "$TUI_RUN_DIR" && printf '%s %s\n' "$1" "$2" >> "$TUI_RUN_DIR/peer-directions")
}

api_error() { # JSON -> sanitized .error text, empty when none
    printf '%s' "$1" | jq -r '(.error // empty) | if type == "object" then (.message // "error") else . end
        | tostring | gsub("[^ -~]"; "") | .[0:160]' 2>/dev/null
}

session_is_connected() { [ -f "$CONNECTED_DROPIN" ]; }
contribution_requested() { [ -f "$CONTRIBUTE_FILE" ]; }

wait_for_lucid() { # SECONDS
    local deadline=$((SECONDS + ${1:-30}))
    while [ "$SECONDS" -lt "$deadline" ]; do
        if [ -r "$LUCID_RUN/control" ] &&
           curl -fsS --max-time 2 "$LUCID_API/api/version" >/dev/null 2>&1; then
            return 0
        fi
        sleep 1
    done
    return 1
}

refresh_session_state() { # cached: at most one control API round every 8 s
    if ! session_is_connected; then
        SESSION_PEERS=0
        SESSION_SHARING=0
        return
    fi
    [ $((SECONDS - SESSION_REFRESHED)) -ge 8 ] || return
    SESSION_REFRESHED=$SECONDS
    local LUCID_API_TIMEOUT=3 count sharing
    count=$(lucid_api GET /api/lucid/peers | jq -r '.enrolled_peers | length' 2>/dev/null)
    sharing=$(lucid_api GET /api/lucid/wasm | jq -r 'if .trusted_circle.sharing == true then 1 else 0 end' 2>/dev/null)
    case $count in ''|*[!0-9]*) count=0 ;; esac
    SESSION_PEERS=$count
    SESSION_SHARING=${sharing:-0}
}

enrolled_peer_ids() { # one enrolled Trusted Circle PeerId per line
    local LUCID_API_TIMEOUT=5
    lucid_api GET /api/lucid/peers | jq -r '.enrolled_peers[]? | strings' 2>/dev/null
}

check_wasm_receipt() {
    local LUCID_API_TIMEOUT=20 cid body
    if [ ! -r "$LUCID_RUN/plasm.json" ] || [ ! -r "$LUCID_RUN/control" ]; then
        WASM_STATUS="Waiting for lucidd runtime"
        LAST_ACTION="lucidd runtime directory not ready yet"
        return 1
    fi
    cid=$(as_lucid cat -- "$LUCID_RUN/plasm.json" 2>/dev/null |
        jq -er '.approved_module_cids[0] | strings | select(test("\\A[0-9a-f]{64}\\z"))' 2>/dev/null || true)
    if [ -z "$cid" ]; then
        WASM_STATUS="No approved WASM module"
        LAST_ACTION="No approved module CID found in lucidd's plasm.json"
        return 1
    fi
    body=$(jq -nc --arg cid "$cid" '{module_cid:$cid,input_utf8:"17 25\n",max_duration_ms:5000,max_memory_bytes:16777216}')
    if lucid_api POST /api/lucid/wasm/execute "$body" |
        jq -e '.execution == "local" and .exit_code == 0 and .stdout == "42" and .receipt_verified == true' >/dev/null 2>&1; then
        WASM_STATUS="Verified (17 + 25 = 42 · Ed25519 receipt)"
        LAST_ACTION="Local signed WASM execution passed"
        return 0
    fi
    WASM_STATUS="Failed (press [L] for logs)"
    LAST_ACTION="Local WASM verification failed"
    return 1
}

chat_stream() { # TARGET BODY RAW_FILE HEADER_FILE -> tokens on stdout; curl status
    local url=$PUBLIC_CHAT_URL
    [ "$1" = local ] && url=$LUCID_API/v1/chat/completions
    printf '%s' "$2" |
        curl -sS -N --fail-with-body --max-time 180 -D "$4" -H 'Content-Type: application/json' \
            -H 'Accept: text/event-stream' --data-binary @- "$url" 2>/dev/null |
        tee "$3" | sse_render_tokens
    return "${PIPESTATUS[1]}"
}

probe_42() { # TARGET -> one summary line; 0 only for a receipt-verified 42
    local target=$1 body raw hdr start footer reply rc
    body=$(chat_request_body "$target" '[{"role":"user","content":"Reply with only the number 42."}]' 32) || return 1
    raw=$(tui_tmp_file) || return 1
    hdr=$(tui_tmp_file) || { rm -f "$raw"; return 1; }
    start=$(now_ms)
    chat_stream "$target" "$body" "$raw" "$hdr" >/dev/null
    rc=$?
    footer=$(sse_receipt_footer "$raw" $(($(now_ms) - start)))
    reply=$(sse_assistant_text "$raw")
    rm -f "$raw" "$hdr"
    if [ "$rc" -eq 0 ] && footer_is_receipt_verified "$footer" && reply_has_42 "$reply"; then
        printf '%s' "$footer"
        return 0
    fi
    if [ "$rc" -ne 0 ] && [ "$footer" = "stream ended before a receipt" ]; then
        footer="unreachable (curl exit $rc)"
    fi
    printf 'FAILED: %s' "$footer"
    return 1
}

# ---------------------------------------------------------------------------
# Screens
# ---------------------------------------------------------------------------

clear_screen() { printf '%s[2J%s[H' "$ESC" "$ESC"; }

screen_title() {
    printf '%s+------------------------------------------------------------------------+%s\n' "$C_RED" "$C_RESET"
    printf '%s|%s  %s%s%s\n' "$C_RED" "$C_RESET" "$C_BOLD$C_WHITE" "$1" "$C_RESET"
    printf '%s+------------------------------------------------------------------------+%s\n\n' "$C_RED" "$C_RESET"
}

pause_key() {
    printf '\n  %sPress any key to return...%s' "$C_DIM" "$C_RESET"
    read -r -s -n 1 _ || true
}

ask_yes_no() { # PROMPT -> 0 only for an explicit yes
    local answer=""
    printf '%s [y/N] ' "$1"
    read -r answer || return 1
    case $answer in y|Y|yes|Yes|YES) return 0 ;; esac
    return 1
}

drain_input() { while read -r -s -n 1 -t 0.05 _; do :; done; }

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
        ver=$(curl -fsS --max-time 1 "$LUCID_API/api/version" 2>/dev/null |
            jq -r '.version // "online" | tostring | gsub("[^A-Za-z0-9._+-]"; "") | .[0:24]' 2>/dev/null)
        [ -n "$ver" ] || ver=online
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

get_power_summary() {
    local status
    status=$(power_status)
    case $status in
        ac) printf 'AC power' ;;
        battery\ *) printf 'Battery %s%%' "${status#battery }" ;;
        *) printf 'No battery detected' ;;
    esac
}

get_storage_summary() {
    local totals sectors disks ro_tag="Overlay (layout not verified)"
    totals=$(disk_write_totals)
    sectors=${totals% *}
    disks=${totals#* }
    overlay_is_ram_only && ro_tag="RO SquashFS + RAM Overlay"
    if [ "$sectors" -eq 0 ]; then
        printf '%s%s · Measured disk writes: 0 sectors (%d disks)%s' "$C_GREEN" "$ro_tag" "$disks" "$C_RESET"
    else
        printf '%s%s · Measured disk writes: %d sectors (%d disks)%s' "$C_YELLOW" "$ro_tag" "$sectors" "$disks" "$C_RESET"
    fi
}

get_boot_proof_line() {
    local summary
    if summary=$(boot_proof_summary); then
        printf '%s%s%s' "$C_GREEN" "$summary" "$C_RESET"
    else
        printf '%s%s%s' "$C_YELLOW" "$summary" "$C_RESET"
    fi
}

get_boot_policy_summary() {
    local mode nowrite
    mode=$(cmdline_value phase.mode)
    nowrite=$(cmdline_value phase.nowrite)
    printf 'Mode %s · No-Write %s' "${mode:-unknown}" "${nowrite:-unknown}"
}

get_session_line() {
    local contrib=0 label
    contribution_requested && contrib=1
    label=$(session_mode_label "$(session_is_connected && echo 1 || echo 0)" "$SESSION_PEERS" "$contrib" "$SESSION_SHARING")
    case $label in
        Private*) printf '%s%s%s' "$C_GREEN" "$label" "$C_RESET" ;;
        *ACTIVE*) printf '%s%s%s' "$C_YELLOW" "$label" "$C_RESET" ;;
        *) printf '%s%s%s' "$C_CYAN" "$label" "$C_RESET" ;;
    esac
}

get_contribution_line() {
    if ! contribution_requested; then
        printf 'OFF (opt-in · Trusted Circle only · Public Pool never)'
    elif [ "$SESSION_SHARING" = 1 ]; then
        printf '%sON · Trusted Circle WASM only · [A] revokes%s' "$C_YELLOW" "$C_RESET"
    else
        printf '%sRequested, lucidd not sharing · [A] revokes%s' "$C_YELLOW" "$C_RESET"
    fi
}

render_screen() {
    local host kernel ram up power net_line lucid_line storage_line proof_line image_line
    host=$(hostname 2>/dev/null || echo "phase-node")
    kernel=$(uname -r 2>/dev/null || echo "linux")
    ram=$(get_ram_summary)
    up=$(get_uptime_summary)
    power=$(get_power_summary)
    net_line=$(get_net_summary)
    lucid_line=$(get_lucid_summary)
    storage_line=$(get_storage_summary)
    proof_line=$(get_boot_proof_line)
    image_line=$(boot_proof_details) || image_line=""

    clear_screen
    printf '%s+------------------------------------------------------------------------+%s\n' "$C_RED" "$C_RESET"
    printf '%s|%s  %sPHASE NODE%s  %s·  Debian 13 Read-Only SquashFS + RAM Overlay%s            %s|%s\n' \
        "$C_RED" "$C_RESET" "$C_BOLD$C_WHITE" "$C_RESET" "$C_WHITE" "$C_RESET" "$C_RED" "$C_RESET"
    printf '%s+------------------------------------------------------------------------+%s\n\n' "$C_RED" "$C_RESET"

    printf '  %sSYSTEM%s\n' "$C_CYAN" "$C_RESET"
    printf '    Host:       %s%s%s   (Uptime %s) · %s\n' "$C_WHITE" "$host" "$C_RESET" "$up" "$kernel"
    printf '    Memory:     %s · %s\n' "$ram" "$power"
    printf '    Storage:    %s\n\n' "$storage_line"

    printf '  %sBOOT%s\n' "$C_CYAN" "$C_RESET"
    printf '    Proof:      %s\n' "$proof_line"
    if [ -n "$image_line" ]; then
        printf '    Image:      %s\n' "$image_line"
    fi
    printf '    Policy:     %s\n\n' "$(get_boot_policy_summary)"

    printf '  %sNETWORK%s\n' "$C_CYAN" "$C_RESET"
    printf '    Link:       %s\n\n' "$net_line"

    printf '  %sLUCID COMPUTE ENGINE%s\n' "$C_CYAN" "$C_RESET"
    printf '    Daemon:     %s\n' "$lucid_line"
    printf '    Session:    %s\n' "$(get_session_line)"
    printf '    Contribute: %s\n' "$(get_contribution_line)"
    printf '    Local WASM: %s\n' "$WASM_STATUS"
    printf '    Live Chat:  %s\n' "$CHAT_STATUS"
    if [ -n "$LAST_ACTION" ]; then
        printf '    Status:     %s%s%s\n' "$C_DIM" "$LAST_ACTION" "$C_RESET"
    fi

    printf '\n%s--------------------------------------------------------------------------%s\n' "$C_DIM" "$C_RESET"
    printf '  %s[C]%s Chat  %s[J]%s Join Circle  %s[A]%s Contribute  %s[W]%s WASM  %s[N]%s Wi-Fi  %s[L]%s Logs\n' \
        "$C_CYAN" "$C_RESET" "$C_CYAN" "$C_RESET" "$C_CYAN" "$C_RESET" "$C_CYAN" "$C_RESET" "$C_CYAN" "$C_RESET" "$C_CYAN" "$C_RESET"
    printf '  %s[S]%s Shell  %s[R]%s Reboot  %s[P]%s Power' \
        "$C_CYAN" "$C_RESET" "$C_CYAN" "$C_RESET" "$C_CYAN" "$C_RESET"
}

# --- [C] Chat --------------------------------------------------------------

chat_history_get() {
    if [ "$1" = local ]; then printf '%s' "$CHAT_HISTORY_LOCAL"; else printf '%s' "$CHAT_HISTORY_PUBLIC"; fi
}

chat_history_set() {
    if [ "$1" = local ]; then CHAT_HISTORY_LOCAL=$2; else CHAT_HISTORY_PUBLIC=$2; fi
}

chat_target_label() {
    if [ "$1" = local ]; then
        printf 'Local / Trusted Circle (127.0.0.1:11434)'
    else
        printf 'Public Pool (chat.phasebased.net)'
    fi
}

chat_banner() {
    clear_screen
    screen_title "LUCID CHAT · $(chat_target_label "$1")"
    printf '  %sContext stays in RAM for this session. /clear forgets it, /back returns.%s\n' "$C_DIM" "$C_RESET"
    printf '  %s/1 Public Pool · /2 Local / Trusted Circle · /t receipt check · /help%s\n' "$C_DIM" "$C_RESET"
}

chat_send() { # TARGET TEXT
    local target=$1 text=$2 hist body raw hdr start elapsed rc footer reply route="" color
    if [ ${#text} -gt "$CHAT_MAX_INPUT" ]; then
        printf '  %sMessage too long (limit %s characters).%s\n' "$C_YELLOW" "$CHAT_MAX_INPUT" "$C_RESET"
        return 1
    fi
    hist=$(chat_history_append "$(chat_history_get "$target")" user "$text") &&
        hist=$(chat_history_trim "$hist") &&
        body=$(chat_request_body "$target" "$hist") || return 1
    raw=$(tui_tmp_file) || return 1
    hdr=$(tui_tmp_file) || { rm -f "$raw"; return 1; }
    printf '\n%slucid ›%s ' "$C_GREEN" "$C_RESET"
    start=$(now_ms)
    chat_stream "$target" "$body" "$raw" "$hdr"
    rc=$?
    elapsed=$(($(now_ms) - start))
    printf '\n'
    [ "$target" = local ] && route=$(response_route "$hdr")
    if footer=$(sse_receipt_footer "$raw" "$elapsed") && [ "$rc" -eq 0 ]; then
        reply=$(sse_assistant_text "$raw")
        if [ -n "$reply" ]; then
            hist=$(chat_history_append "$hist" assistant "$reply") && chat_history_set "$target" "$hist"
        fi
        color=$C_YELLOW
        footer_is_receipt_verified "$footer" && color=$C_GREEN
        printf '  %s%s%s%s\n' "$color" "$footer" "${route:+ · via $route}" "$C_RESET"
        [ "$target" = public ] && CHAT_STATUS=$footer
    else
        if [ "$rc" -gt 128 ]; then
            footer="interrupted"
        elif [ "$rc" -ne 0 ] && [ "$footer" = "stream ended before a receipt" ]; then
            footer="no answer (offline, refused or HTTP error; curl exit $rc)"
        fi
        # The unanswered turn is not kept, so a retry sends the same context.
        printf '  %s✗ %s%s\n' "$C_RED" "$footer" "$C_RESET"
    fi
    rm -f "$raw" "$hdr"
}

receipt_health_check() {
    local line
    printf '\n  %sReceipt health check%s\n' "$C_CYAN" "$C_RESET"
    if is_private_boot; then
        printf '    Public Pool:     %soff in Private boots%s\n' "$C_DIM" "$C_RESET"
    elif line=$(probe_42 public); then
        printf '    Public Pool:     %s%s%s\n' "$C_GREEN" "$line" "$C_RESET"
        CHAT_STATUS=$line
    else
        printf '    Public Pool:     %s%s%s\n' "$C_RED" "$line" "$C_RESET"
        CHAT_STATUS="Unreachable (check Wi-Fi / internet)"
    fi
    if check_wasm_receipt; then
        printf '    Local WASM:      %s%s%s\n' "$C_GREEN" "$WASM_STATUS" "$C_RESET"
    else
        printf '    Local WASM:      %s%s%s\n' "$C_RED" "$WASM_STATUS" "$C_RESET"
    fi
    if session_is_connected; then
        if line=$(probe_42 local); then
            printf '    Trusted Circle:  %s%s%s\n' "$C_GREEN" "$line" "$C_RESET"
        else
            printf '    Trusted Circle:  %s%s%s\n' "$C_RED" "$line" "$C_RESET"
        fi
    fi
}

chat_loop() { # TARGET
    local target=$1 line
    chat_banner "$target"
    while true; do
        printf '\n'
        line=""
        # Never read -e: readline's shell-expand-line and edit-and-execute-command
        # bindings would run commands as root. The console line discipline still
        # gives Backspace, Ctrl-U and Ctrl-W.
        IFS= read -r -p 'you › ' line || return 0
        case $line in
            '') continue ;;
            /back|/b|/quit|/q|/exit) return 0 ;;
            /clear)
                chat_history_set "$target" '[]'
                chat_banner "$target"
                printf '  Context cleared.\n' ;;
            /1|/public)
                target=public
                chat_banner "$target" ;;
            /2|/local)
                if session_is_connected; then
                    target=local
                    chat_banner "$target"
                else
                    printf '  %sJoin a Trusted Circle with [J] first.%s\n' "$C_YELLOW" "$C_RESET"
                fi ;;
            /t|/test|/health) receipt_health_check ;;
            /help|/h)
                printf '  /clear forget context · /back dashboard · /1 Public Pool · /2 Local / Trusted Circle · /t receipt check\n' ;;
            /*) printf '  Unknown command (/help).\n' ;;
            *) chat_send "$target" "$line" ;;
        esac
    done
}

chat_screen() {
    local key
    while true; do
        clear_screen
        screen_title "LUCID CHAT"
        if is_private_boot; then
            printf '  Private boots keep networking off, so there is no chat target.\n'
            pause_key
            return
        fi
        printf '  %s[1]%s %s\n' "$C_CYAN" "$C_RESET" "$(chat_target_label public)"
        if session_is_connected; then
            printf '  %s[2]%s %s\n' "$C_CYAN" "$C_RESET" "$(chat_target_label local)"
        else
            printf '  %s[2] %s — join a Trusted Circle with [J] first%s\n' "$C_DIM" "$(chat_target_label local)" "$C_RESET"
        fi
        printf '  %s[T]%s Receipt Health Check\n' "$C_CYAN" "$C_RESET"
        printf '  %s[B]%s Back to dashboard\n' "$C_CYAN" "$C_RESET"
        read -r -s -n 1 key || return
        case $key in
            1) chat_loop public ;;
            2) session_is_connected && chat_loop local ;;
            t|T) receipt_health_check; pause_key ;;
            b|B|q|Q) return ;;
            "$ESC") drain_input; return ;;
        esac
    done
}

# --- [J] Join Trusted Circle -----------------------------------------------

start_connected_session() { # [SCOPE=full|lan]
    local scope=${1:-full} dir=${CONNECTED_DROPIN%/*} tmp=$CONNECTED_DROPIN.tmp.$$
    is_private_boot && return 1
    critical_begin
    # restart keeps /run/lucid (RuntimeDirectoryPreserve=restart).
    if mkdir -p "$dir" && chmod 0755 "$dir" &&
       connected_dropin_text "$(cmdline_value phase.mode)" "$scope" > "$tmp" && chmod 0644 "$tmp" &&
       mv -f "$tmp" "$CONNECTED_DROPIN" &&
       systemctl daemon-reload && systemctl restart lucidd.service && wait_for_lucid 30; then
        critical_end
        SESSION_REFRESHED=-1000
        return 0
    fi
    # Roll back to the isolated default: a failed start never leaves peer
    # networking armed for the next lucidd restart.
    rm -f "$tmp" "$CONNECTED_DROPIN"
    rmdir "$dir" 2>/dev/null || true
    systemctl daemon-reload
    systemctl restart lucidd.service
    critical_end
    SESSION_REFRESHED=-1000
    return 1
}

ensure_connected_session() {
    local mode scope=full key
    is_private_boot && return 1
    session_is_connected && return 0
    mode=$(cmdline_value phase.mode)
    clear_screen
    screen_title "START A CONNECTED SESSION (RAM-ONLY)"
    printf '  Joining a Trusted Circle needs peer networking, which is off by default:\n\n'
    printf '   • It stays consume-only: no model runs here and nothing lists this node publicly.\n'
    printf '   • Identity, pairings and grants live in /run/lucid (tmpfs): 0 disk writes,\n'
    printf '     gone at power-off or with [J] → Disconnect.\n'
    printf '   • Trusted Circle WASM contribution stays OFF until you press [A].\n\n'
    if [ "$mode" = local ]; then
        printf '  Choose peer networking scope for this local-boot session:\n'
        printf '    %s[1]%s Full Circle (Spoken codes + Nearby)\n' "$C_CYAN" "$C_RESET"
        printf '        Explicit opt-in: enables Phase Internet bootstrap, relays, and LAN mDNS.\n'
        printf '    %s[2]%s LAN-focused (Nearby Wi-Fi only)\n' "$C_CYAN" "$C_RESET"
        printf '        Disables default Internet bootstrap and relay circuits (Spoken codes will not reach public DHT).\n'
        printf '    %s[B]%s Cancel\n\n' "$C_CYAN" "$C_RESET"
        drain_input
        printf '  Press 1 or 2 to proceed (any other key cancels): '
        read -r -s -n 1 key || return 1
        printf '\n'
        case $key in
            1) scope=full ;;
            2) scope=lan ;;
            *) return 1 ;;
        esac
    else
        printf '   • lucidd restarts with Phase bootstrap, relay circuits and LAN discovery\n'
        printf '     (mDNS) so spoken codes and nearby pairing can reach your devices.\n\n'
        ask_yes_no "  Start the Connected session?" || return 1
    fi
    printf '\n  Restarting lucidd with Trusted Circle networking...\n'
    if start_connected_session "$scope"; then
        LAST_ACTION="Connected session started (RAM-only)"
        return 0
    fi
    printf '  %sThe Connected session did not start; lucidd is back in isolated mode.\n  [L] shows its logs.%s\n' "$C_RED" "$C_RESET"
    pause_key
    return 1
}

disconnect_session() {
    local rc=0
    critical_begin
    rm -f "$CONTRIBUTE_FILE" "$CONNECTED_DROPIN" "$TUI_RUN_DIR/peer-directions"
    rmdir "${CONNECTED_DROPIN%/*}" 2>/dev/null || true
    # stop (not restart) removes RuntimeDirectory=/run/lucid: identity, control
    # token, pairings and grants. Remove anything left so nothing carries over.
    if systemctl daemon-reload && systemctl stop lucidd.service; then
        rm -rf -- "${LUCID_RUN:?}"
    else
        rc=1
    fi
    systemctl start lucidd.service || rc=1
    critical_end
    CHAT_HISTORY_LOCAL='[]'
    SESSION_PEERS=0
    SESSION_SHARING=0
    SESSION_REFRESHED=-1000
    wait_for_lucid 30 || rc=1
    return $rc
}

ask_mutual() { # sets PAIR_MUTUAL
    PAIR_MUTUAL=false
    printf '\n  Pair both ways (mutual)? Mutual lets this node use the peer for chat AND\n'
    printf '  lets the peer send Trusted Circle WASM work here once you press [A] (OFF\n'
    printf '  now). One-way pairing gives only one side access; the result says which.\n'
    if ask_yes_no "  Pair both ways?"; then PAIR_MUTUAL=true; fi
}

pair_cancel() { # SESSION_ID
    lucid_api POST /api/lucid/pair/cancel "$(jq -nc --arg id "$1" '{session_id: $id}')" >/dev/null 2>&1
}

pair_confirm_sas() { # SESSION_ID SAS PEER_LABEL -> 0 when approved
    local pretty approve=false body resp err
    if ! pretty=$(format_sas "$2"); then
        printf '\n  %sThe pairing did not produce a valid 6-digit code; cancelled.%s\n' "$C_RED" "$C_RESET"
        pair_cancel "$1"
        return 1
    fi
    printf '\n\n  Compare the six digits shown on %s:\n\n' "${3:-the other device}"
    printf '          %s%s%s\n\n' "$C_BOLD$C_WHITE" "$pretty" "$C_RESET"
    ask_yes_no "  Do both devices show exactly these digits?" && approve=true
    body=$(jq -nc --arg id "$1" --argjson approve "$approve" --argjson mutual "$PAIR_MUTUAL" \
        '{session_id: $id, approve: $approve, accept_mutual: $mutual}')
    resp=$(lucid_api POST /api/lucid/pair/confirm "$body")
    if [ "$approve" != true ]; then
        printf '  Rejected: nothing was paired.\n'
        return 1
    fi
    err=$(api_error "$resp")
    if [ -n "$err" ] || [ -z "$resp" ]; then
        printf '  %sConfirmation failed: %s%s\n' "$C_RED" "${err:-lucidd unreachable}" "$C_RESET"
        return 1
    fi
    printf '  Approved. Waiting for the other device...\n'
    return 0
}

pair_follow() { # SESSION_ID -> 0 once pairing completed
    local sid=$1 info state label key dir msg deadline=$((SECONDS + 150))
    while [ "$SECONDS" -lt "$deadline" ]; do
        info=$(lucid_api GET /api/lucid/pair/pending |
            jq -c --arg id "$sid" 'first(.sessions[]? | select(.session_id == $id))' 2>/dev/null)
        if [ -z "$info" ]; then
            printf '\n  %sThe pairing session ended (expired or removed).%s\n' "$C_YELLOW" "$C_RESET"
            return 1
        fi
        state=$(printf '%s' "$info" | jq -r '.state' 2>/dev/null)
        printf '\r  %s%s[K' "$(pair_session_line "$info")" "$ESC"
        case $state in
            awaiting_confirm)
                label=$(printf '%s' "$info" | jq -r '.peer_label // "" | gsub("[^ -~·]"; "")' 2>/dev/null)
                pair_confirm_sas "$sid" "$(printf '%s' "$info" | jq -r '.sas_code // ""' 2>/dev/null)" "$label" || return 1
                continue ;;
            completed)
                SESSION_REFRESHED=-1000
                dir=$(pair_direction "$info")
                record_peer_direction "$(printf '%s' "$info" | jq -r '.peer_id // empty' 2>/dev/null)" "$dir" || true
                case $dir in
                    mutual) msg='✓ Paired · Mutual Trusted Circle (RAM-only)' ;;
                    outbound) msg='✓ Paired one-way · this node can use the peer; it cannot send work here' ;;
                    inbound) msg='✓ Paired one-way · the peer can use this node; this node cannot use it' ;;
                    *) msg='✓ Paired (RAM-only)' ;;
                esac
                printf '\n\n  %s%s%s\n' "$C_GREEN" "$msg" "$C_RESET"
                LAST_ACTION="Trusted Circle pairing completed"
                return 0 ;;
            failed|cancelled|burned|expired)
                printf '\n\n  %s✗ %s%s\n' "$C_RED" "$(pair_session_line "$info")" "$C_RESET"
                return 1 ;;
        esac
        if read -r -s -n 1 -t 1 key; then
            case $key in
                b|B|q|Q|"$ESC")
                    pair_cancel "$sid"
                    printf '\n  Pairing cancelled.\n'
                    return 1 ;;
            esac
        fi
    done
    pair_cancel "$sid"
    printf '\n  %sPairing timed out.%s\n' "$C_YELLOW" "$C_RESET"
    return 1
}

pair_with_code() {
    local code="" body resp err sid
    clear_screen
    screen_title "JOIN WITH A SPOKEN CODE"
    printf '  On LUCID Desktop choose Trusted Circle → Pair with code, then type the\n'
    printf '  words it shows (for example 742-coral-pine).\n\n'
    IFS= read -r -p '  Spoken code: ' code || return
    if ! valid_spoken_code "$code"; then
        printf '  %sThat does not look like a spoken code.%s\n' "$C_YELLOW" "$C_RESET"
        pause_key
        return
    fi
    ask_mutual
    # The code reaches jq through stdin and lucidd through a private file.
    body=$(printf '%s' "$code" | jq -Rc --argjson mutual "$PAIR_MUTUAL" '{code: ., accept_mutual: $mutual}')
    code=""
    printf '\n  Looking up the code (up to 30 s)...\n'
    resp=$(LUCID_API_TIMEOUT=40 lucid_api POST /api/lucid/pair/code/join "$body")
    body=""
    err=$(api_error "$resp")
    sid=$(printf '%s' "$resp" | jq -r '.session_id // empty' 2>/dev/null)
    if [ -n "$err" ] || [ -z "$sid" ]; then
        printf '  %s✗ %s%s\n' "$C_RED" "${err:-lucidd unreachable}" "$C_RESET"
        pause_key
        return
    fi
    printf '  %sPress [B] to cancel.%s\n' "$C_DIM" "$C_RESET"
    pair_follow "$sid"
    pause_key
}

pair_nearby() {
    local resp err started=$SECONDS until now left key pid pending sid self_label
    ask_mutual
    resp=$(lucid_api GET '/api/lucid/pair/nearby?discoverable=1')
    err=$(api_error "$resp")
    if [ -n "$err" ] || [ -z "$resp" ]; then
        printf '  %s✗ %s%s\n' "$C_RED" "${err:-lucidd unreachable}" "$C_RESET"
        pause_key
        return
    fi
    if ! printf '%s' "$resp" | jq -e '.available == true' >/dev/null 2>&1; then
        printf '\n  %s%s%s\n' "$C_YELLOW" "$(nearby_unavailable_reason "$(printf '%s' "$resp" | jq -r '.reason // ""')")" "$C_RESET"
        pause_key
        return
    fi
    while [ $((SECONDS - started)) -lt "$PAIR_WINDOW_MAX" ]; do
        # A device that started pairing with us waits for our SAS comparison.
        pending=$(lucid_api GET /api/lucid/pair/pending |
            jq -r 'first(.sessions[]? | select(.state == "awaiting_confirm") | .session_id) // empty' 2>/dev/null)
        if [ -n "$pending" ]; then
            printf '\n\n  %sIncoming pairing request.%s\n' "$C_CYAN" "$C_RESET"
            pair_follow "$pending"
            pause_key
            break
        fi
        now=$(date +%s)
        until=$(printf '%s' "$resp" | jq -r '.discoverable_until // 0' 2>/dev/null)
        case $until in ''|*[!0-9]*) until=0 ;; esac
        left=$((until - now))
        [ "$left" -ge 0 ] || left=0
        self_label=$(nearby_local_label "$resp")
        clear_screen
        screen_title "NEARBY WI-FI PAIRING (6-DIGIT SAS)"
        if [ -n "$self_label" ]; then
            printf '  This device: %s%s%s\n\n' "$C_BOLD$C_WHITE" "$self_label" "$C_RESET"
        fi
        printf '  This node is discoverable on this network for %ss. On LUCID Desktop open\n' "$left"
        printf '  Trusted Circle → Nearby, or pick a device below. Both screens then show\n'
        printf '  the same six digits before anything is approved.\n\n'
        printf '%s' "$resp" | jq -r '
            def clean: tostring | gsub("[^ -~·]"; "") | .[0:60];
            if (.peers | length) == 0 then "  (no LUCID devices visible yet)"
            else .peers[:9] | to_entries[] | "  [\(.key + 1)] \(.value.label | clean)"
                + (if .value.already_enrolled then "  · enrolled (\(.value.enrollment_direction | clean))" else "" end)
            end' 2>/dev/null
        printf '\n  %s[1-9] pair · [B] back%s\n' "$C_DIM" "$C_RESET"
        if read -r -s -n 1 -t 3 key; then
            case $key in
                [1-9])
                    pid=$(printf '%s' "$resp" | jq -r --argjson i "$key" '.peers[$i - 1].peer_id // empty' 2>/dev/null)
                    [ -n "$pid" ] || continue
                    resp=$(lucid_api POST /api/lucid/pair/nearby/start \
                        "$(jq -nc --arg peer "$pid" --argjson mutual "$PAIR_MUTUAL" '{peer_id: $peer, mutual: $mutual}')")
                    err=$(api_error "$resp")
                    sid=$(printf '%s' "$resp" | jq -r '.session_id // empty' 2>/dev/null)
                    if [ -n "$err" ] || [ -z "$sid" ]; then
                        printf '\n  %s✗ %s%s\n' "$C_RED" "${err:-lucidd unreachable}" "$C_RESET"
                    else
                        printf '\n  %sPress [B] to cancel.%s\n' "$C_DIM" "$C_RESET"
                        pair_follow "$sid"
                    fi
                    pause_key
                    break ;;
                b|B|q|Q) break ;;
                "$ESC") drain_input; break ;;
            esac
        fi
        if [ "$left" -le 5 ]; then
            resp=$(lucid_api GET '/api/lucid/pair/nearby?discoverable=1')
        else
            resp=$(lucid_api GET /api/lucid/pair/nearby)
        fi
        [ -n "$resp" ] || break
    done
    # Close the discoverability window as soon as the user leaves.
    lucid_api GET '/api/lucid/pair/nearby?discoverable=0' >/dev/null 2>&1
}

join_screen() {
    local key
    while true; do
        refresh_session_state
        clear_screen
        screen_title "JOIN TRUSTED CIRCLE"
        if is_private_boot; then
            printf '  Private boots keep every peer link off by design. Reboot in Internet or\n'
            printf '  Local mode to join a Trusted Circle.\n'
            pause_key
            return
        fi
        printf '  Session: %s\n\n' "$(get_session_line)"
        printf '  %s[1]%s Enter spoken code (from LUCID Desktop, e.g. 742-coral-pine)\n' "$C_CYAN" "$C_RESET"
        printf '  %s[2]%s Nearby Wi-Fi discovery (6-digit SAS)\n' "$C_CYAN" "$C_RESET"
        if session_is_connected; then
            printf '  %s[3]%s Disconnect & return to isolated mode (scrubs RAM identity and pairings)\n' "$C_CYAN" "$C_RESET"
        fi
        printf '  %s[B]%s Back to dashboard\n' "$C_CYAN" "$C_RESET"
        read -r -s -n 1 key || return
        case $key in
            1) ensure_connected_session && pair_with_code ;;
            2) ensure_connected_session && pair_nearby ;;
            3)
                session_is_connected || continue
                printf '\n'
                if ask_yes_no "  Disconnect, scrub /run/lucid and restart lucidd isolated?"; then
                    printf '  Disconnecting...\n'
                    if disconnect_session; then
                        LAST_ACTION="Isolated again: RAM identity and pairings scrubbed"
                    else
                        LAST_ACTION="Disconnect incomplete: check [L] logs, or power off to be certain"
                    fi
                fi ;;
            b|B|q|Q) return ;;
            "$ESC") drain_input; return ;;
        esac
    done
}

# --- [A] Opt-in Trusted Circle WASM contribution ---------------------------

write_contribute_request() { # REQUEST_JSON
    local tmp
    mkdir -p "$SESSION_DIR" && chmod 0755 "$SESSION_DIR" || return 1
    tmp=$CONTRIBUTE_FILE.tmp.$$
    if printf '%s\n' "$1" > "$tmp" && chmod 0644 "$tmp" && mv -f "$tmp" "$CONTRIBUTE_FILE"; then
        return 0
    fi
    rm -f "$tmp"
    return 1
}

wasm_sharing_is() { # true|false -> 0 once lucidd reports that state (polls 3 s)
    local i
    for i in 1 2 3 4 5 6; do
        [ "$(lucid_api GET /api/lucid/wasm | jq -r '.trusted_circle.sharing' 2>/dev/null)" = "$1" ] && return 0
        sleep 0.5
    done
    return 1
}

contribution_disable() {
    critical_begin
    rm -f "$CONTRIBUTE_FILE"
    # lucidd re-reads plasm.json every 250 ms and cancels in-flight remote
    # guests once sharing is withdrawn, so no restart is needed. The rewrite
    # runs as lucid inside lucid's own directory (see as_lucid).
    if [ -f "$LUCID_RUN/plasm.json" ]; then
        as_lucid sh -c 'umask 077; cd "$1" || exit 1
            t=$(mktemp plasm.json.XXXXXXXX) || exit 1
            if jq ". + {share_wasm: false, circle_submitters: []}" plasm.json > "$t"; then
                mv -f "$t" plasm.json
            else
                rm -f "$t"
                exit 1
            fi' sh "$LUCID_RUN" 2>/dev/null || true
    fi
    SESSION_REFRESHED=-1000
    if ! wasm_sharing_is false; then
        systemctl restart lucidd.service
        wait_for_lucid 30
    fi
    if wasm_sharing_is false; then
        critical_end
        LAST_ACTION="Contribution OFF: Trusted Circle WASM grants withdrawn"
    else
        critical_end
        LAST_ACTION="WARNING: Could not confirm WASM revocation; check [L] logs"
    fi
}

contribution_enable() {
    local private=0 connected=0 peers="" peer hex note shown="" skipped="" count=0 power_rc=0 reason status request
    clear_screen
    screen_title "TRUSTED CIRCLE WASM CONTRIBUTION (OPT-IN)"
    is_private_boot && private=1
    if session_is_connected; then
        connected=1
        peers=$(enrolled_peer_ids)
    fi
    # Only peers whose PeerId decodes to an Ed25519 key can be granted; the
    # decoded ones are plain base58, safe to print. lucidd admits WASM only
    # from peers it granted access (mutual or inbound), so one-way pairings
    # where only this node can use the peer are left out.
    set --
    while IFS= read -r peer; do
        [ -n "$peer" ] || continue
        hex=$(peer_id_to_ed25519_hex "$peer") || continue
        case $(peer_direction_of "$peer") in
            outbound)
                skipped="$skipped    • $(peer_short "$peer")  (one-way: it cannot send work to this node)
"
                continue ;;
            mutual|inbound) note="" ;;
            *) note="  (paired outside this console)" ;;
        esac
        set -- "$@" "$hex"
        shown="$shown    • $(peer_short "$peer")$note
"
        count=$((count + 1))
    done <<EOF
$peers
EOF
    contribution_power_check "$POWER_SUPPLY_DIR"
    power_rc=$?
    if ! reason=$(contribution_preflight "$private" "$connected" "$count" "$power_rc"); then
        if [ "$private" = 0 ] && [ "$connected" = 1 ] && [ "$count" -lt 1 ] && [ -n "$skipped" ]; then
            reason="No paired peer can send work to this node: pair again with [J] and choose both ways."
            printf '%s\n' "$skipped"
        fi
        printf '  %s%s%s\n' "$C_YELLOW" "$reason" "$C_RESET"
        LAST_ACTION="Contribution stays OFF: $reason"
        pause_key
        return
    fi
    status=$(lucid_api GET /api/lucid/wasm)
    printf '  Lets your enrolled Trusted Circle peers run approved WASM jobs on this\n'
    printf '  node. The grant names only their keys: the Public Pool can never submit.\n\n'
    printf '  %sTrusted Circle peers%s\n%s' "$C_CYAN" "$C_RESET" "$shown"
    [ -z "$skipped" ] || printf '  %sNot included%s\n%s' "$C_CYAN" "$C_RESET" "$skipped"
    printf '  %sApproved module CIDs%s\n' "$C_CYAN" "$C_RESET"
    printf '%s' "$status" | jq -r '.approved_module_cids[]? | strings | gsub("[^0-9a-f]"; "") | "    • \(.)"' 2>/dev/null
    printf '  %sBounds%s\n' "$C_CYAN" "$C_RESET"
    printf '%s' "$status" | jq -r 'def num(f): (f | numbers) // 0;
        "    CPU: ≤ \(num(.max_concurrent_jobs) | floor) concurrent jobs × 1 core · RAM: ≤ \(num(.max_memory_bytes) / 1048576 | floor) MiB per job",
        "    Time: ≤ \(num(.max_duration_ms) / 1000 | floor) s per job · lucidd capped at 512 MiB (MemoryMax)"' 2>/dev/null
    printf '    Power: %s' "$(get_power_summary)"
    [ "$reason" = Ready. ] || printf ' · %s%s%s' "$C_YELLOW" "$reason" "$C_RESET"
    printf '\n\n'
    ask_yes_no "  Enable contribution for this RAM session?" || { LAST_ACTION="Contribution stays OFF"; return; }
    if ! request=$(contribute_request_json "$@") || ! write_contribute_request "$request"; then
        LAST_ACTION="Contribution stays OFF: could not record the request"
        return
    fi
    printf '\n  Restarting lucidd with the Trusted Circle grant...\n'
    critical_begin
    # restart keeps this boot's identity and pairings (RuntimeDirectoryPreserve=restart).
    systemctl restart lucidd.service
    if wait_for_lucid 30 && wasm_sharing_is true; then
        critical_end
        SESSION_REFRESHED=-1000
        LAST_ACTION="Contribution ON for $(peer_count_label "$count") (Trusted Circle only) · [A] revokes"
        return
    fi
    critical_end
    contribution_disable
    LAST_ACTION="lucidd did not start sharing (privacy mode or unsupported); contribution is OFF"
}

contribution_toggle() {
    if contribution_requested; then
        contribution_disable
    else
        contribution_enable
    fi
}

# --- [S] Shell gate -----------------------------------------------------------

open_shell() {
    local answer=""
    clear_screen
    if shell_unlock_required; then
        printf '  %sThe recovery shell is locked on standard boots (kiosk/appliance use).%s\n' "$C_YELLOW" "$C_RESET"
        printf '  It runs as root, in RAM only. Boot with phase.dev=1 to skip this prompt.\n\n'
        IFS= read -r -t 60 -p "Type 'unlock-shell' to open a root recovery shell (RAM-only): " answer || true
        if ! shell_unlock_phrase_ok "$answer"; then
            LAST_ACTION="Shell stays locked"
            return
        fi
    fi
    printf '\nEntering interactive Phase shell. Type '\''exit'\'' to return to Phase TUI.\n'
    /bin/bash || true
    LAST_ACTION="Returned from recovery shell"
}

main() {
    local key rc
    # Ctrl-C ends a chat stream or prompt, not the console; Ctrl-Z never stops it.
    trap ':' INT
    trap '' QUIT TSTP
    (umask 077 && mkdir -p "$TUI_RUN_DIR") 2>/dev/null || true
    rm -f "$TUI_RUN_DIR"/tmp.* 2>/dev/null || true
    while true; do
        refresh_session_state
        render_screen
        key=""
        read -r -s -n 1 -t 2 key
        rc=$?
        if [ "$rc" -ne 0 ]; then
            # 1 = no terminal input (hangup): do not spin.
            [ "$rc" -eq 1 ] && sleep 1
            continue
        fi
        case $key in
            "$ESC") drain_input ;;
            w|W)
                LAST_ACTION="Running local signed WASM check..."
                render_screen
                check_wasm_receipt || true
                ;;
            c|C) chat_screen ;;
            j|J) join_screen ;;
            a|A) contribution_toggle ;;
            n|N)
                if is_private_boot; then
                    LAST_ACTION="Wi-Fi disabled in Private offline mode"
                elif [ -x /usr/lib/phase/net-wifi.sh ]; then
                    PHASE_MODE="$(boot_mode)" /usr/lib/phase/net-wifi.sh || true
                    LAST_ACTION="Wi-Fi configuration updated"
                fi
                ;;
            l|L)
                clear_screen
                printf '%s=== Recent lucidd logs (press any key to return) ===%s\n\n' "$C_CYAN" "$C_RESET"
                journalctl -u lucidd.service -n 28 --no-pager 2>/dev/null || echo "No journal entries yet."
                read -r -s -n 1 _ || true
                ;;
            s|S) open_shell ;;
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
    done
}

if [ "${PHASE_TUI_SOURCE_ONLY:-0}" != 1 ]; then
    main "$@"
fi
