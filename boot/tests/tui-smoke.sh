#!/bin/bash
# Source the console TUI helpers (no UI, systemctl or network) and check the
# boot-proof, disk-write, power, shell-gate, session-mode, PeerId and SSE
# parsers against fixtures. Runs from any directory under macOS bash 3.2 and
# Linux bash 5; needs jq.
# The TUI helpers read the path and limit globals this test reassigns.
# shellcheck disable=SC2034
set -u
cd "$(dirname "$0")/../.." || exit 1
command -v jq >/dev/null 2>&1 || { echo "FAIL tui-smoke needs jq" >&2; exit 1; }
work=$(mktemp -d "${TMPDIR:-/tmp}/phase-tui-smoke.XXXXXXXX")
trap 'rm -rf "$work"' EXIT
tui=boot/rootfs/usr/lib/phase/phase-console-tui.sh
# shellcheck source=boot/rootfs/usr/lib/phase/phase-console-tui.sh
PHASE_TUI_SOURCE_ONLY=1 . "$tui"

fails=0
mark=0
check() { # NAME ACTUAL EXPECTED
    [ "$2" = "$3" ] && return 0
    printf 'FAIL %s\n  expected: [%s]\n  actual:   [%s]\n' "$1" "$3" "$2" >&2
    fails=$((fails + 1))
}
check_rc() { # NAME EXPECTED_RC COMMAND...
    local name=$1 want=$2 got
    shift 2
    "$@" >/dev/null 2>&1
    got=$?
    check "$name" "rc=$got" "rc=$want"
}
section() { # NAME: print PASS when the section added no failures
    [ "$fails" -eq "$mark" ] && echo "PASS $1"
    mark=$fails
}

# --- Boot proof --------------------------------------------------------------
BOOT_PROOF_FILE=$work/absent.json
out=$(boot_proof_summary); rc=$?
check "missing proof" "$out|$rc" "Unverified / Direct boot (no boot-proof.json)|1"
proof=$work/proof.json
cat > "$proof" <<'JSON'
{"verified": true, "mode": "internet", "channel": "stable", "arch": "x86_64",
 "manifest_version": 7, "keyid": "0123456789abcdef0123456789abcdef",
 "kernel_sha256": "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
 "initramfs_sha256": "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
 "time_source": "https-date"}
JSON
BOOT_PROOF_FILE=$proof
out=$(boot_proof_summary); rc=$?
check "verified proof" "$out|$rc" "Verified Ed25519 · gen 7 · key 0123456789abcdef · time https-date|0"
check "proof details" "$(boot_proof_details)" "internet · stable · x86_64 · kernel aaaaaaaaaaaa · initramfs bbbbbbbbbbbb"
printf '%s' '{"verified": false, "keyid": "k", "manifest_version": 1}' > "$work/false.json"
out=$(boot_proof_summary "$work/false.json"); rc=$?
check "verified=false" "$out|$rc" "UNVERIFIED (boot-proof.json reports verified=false)|1"
check_rc "no details unless verified" 1 boot_proof_details "$work/false.json"
printf '%s' '{"verified": "true", "keyid": "k", "manifest_version": 1}' > "$work/string.json"
out=$(boot_proof_summary "$work/string.json"); rc=$?
check "verified must be boolean" "$out|$rc" "Unverified (boot-proof.json incomplete)|1"
printf '%s' '{"verified": true, "manifest_version": 3}' > "$work/nokey.json"
out=$(boot_proof_summary "$work/nokey.json"); rc=$?
check "proof without keyid" "$out|$rc" "Unverified (boot-proof.json incomplete)|1"
printf '{"verified": true,' > "$work/broken.json"
out=$(boot_proof_summary "$work/broken.json"); rc=$?
check "malformed proof" "$out|$rc" "Unverified (boot-proof.json unreadable)|1"
cat "$proof" "$proof" > "$work/twice.json"
out=$(boot_proof_summary "$work/twice.json"); rc=$?
check "two JSON documents" "$out|$rc" "Unverified (boot-proof.json unreadable)|1"
ln -s "$proof" "$work/link.json"
out=$(boot_proof_summary "$work/link.json"); rc=$?
check "symlinked proof" "$out|$rc" "Unverified (boot-proof.json is not a regular file)|1"
printf '%s' '{"verified": true, "keyid": "\u001b]0;owned\u0007k", "manifest_version": "\u001b[2J9", "time_source": "rtc"}' > "$work/escape.json"
out=$(boot_proof_summary "$work/escape.json")
case $out in *"$ESC"*|*$'\a'*) check "proof strips terminal escapes" "escape present" "none" ;; esac
check "proof escape sanitized" "$out" "Verified Ed25519 · gen __2J9 · key __0_owned_k · time rtc"
jq '.keyid = "sha256:9f86d081884c7d659a2feaa0c55ad015a3bf4f1b2b0b822cd15d6c15b0f00a08"' "$proof" > "$work/sha.json"
check "sha256: keyid shows 16 hex" "$(boot_proof_summary "$work/sha.json")" \
    "Verified Ed25519 · gen 7 · key 9f86d081884c7d65 · time https-date"
jq 'del(.keyid)' "$proof" > "$work/nokey-details.json"
check_rc "no image line for an incomplete proof" 1 boot_proof_details "$work/nokey-details.json"
section "boot-proof parser (verified, missing, false, malformed, link, escapes)"

# --- Disk writes and overlay ---------------------------------------------------
SYS_BLOCK_DIR=$work/block
for dev in sda nvme0n1 loop0 zram0 dm-0; do mkdir -p "$SYS_BLOCK_DIR/$dev"; done
stat_line() { printf '    1234        0    56789       10        %s        0        %s        0        0       20       30\n' "$1" "$2"; }
stat_line 0 0 > "$SYS_BLOCK_DIR/sda/stat"
stat_line 0 0 > "$SYS_BLOCK_DIR/nvme0n1/stat"
stat_line 9 999 > "$SYS_BLOCK_DIR/loop0/stat"
stat_line 4 400 > "$SYS_BLOCK_DIR/zram0/stat"
stat_line 5 555 > "$SYS_BLOCK_DIR/dm-0/stat"
check "zero writes on physical disks" "$(disk_write_totals)" "0 2"
stat_line 3 2048 > "$SYS_BLOCK_DIR/sda/stat"
check "non-zero writes counted" "$(disk_write_totals)" "2048 2"
check "empty block dir" "$(disk_write_totals "$work/noblock")" "0 0"
MOUNTS_FILE=$work/mounts
cat > "$MOUNTS_FILE" <<'MOUNTS'
/dev/loop0 /run/lower squashfs ro,relatime,errors=continue 0 0
tmpfs /run tmpfs rw,nosuid,nodev,mode=755 0 0
overlay / overlay rw,relatime,lowerdir=/run/lower,upperdir=/run/upper,workdir=/run/work 0 0
MOUNTS
check_rc "RO SquashFS + RAM overlay" 0 overlay_is_ram_only
grep -v '^tmpfs /run ' "$MOUNTS_FILE" > "$work/mounts.nortmpfs"
check_rc "overlay without tmpfs /run" 1 overlay_is_ram_only "$work/mounts.nortmpfs"
sed 's#upperdir=/run/upper#upperdir=/mnt/disk/upper#' "$MOUNTS_FILE" > "$work/mounts.disk"
check_rc "overlay upper on disk" 1 overlay_is_ram_only "$work/mounts.disk"
section "disk-write counter and overlay verification"

# --- Power / battery guard ---------------------------------------------------
supply() { # DIR NAME TYPE [file=value...]
    local dir=$1/$2 kv
    mkdir -p "$dir"
    echo "$3" > "$dir/type"
    shift 3
    for kv in "$@"; do echo "${kv#*=}" > "$dir/${kv%%=*}"; done
}
p=$work/power-ac; supply "$p" AC Mains online=1; supply "$p" BAT0 Battery capacity=20 status=Discharging
check "AC online wins" "$(power_status "$p")" "ac"
check_rc "AC passes guard" 0 contribution_power_check "$p"
p=$work/power-low; supply "$p" AC Mains online=0; supply "$p" BAT0 Battery capacity=25 status=Discharging
check "low battery" "$(power_status "$p")" "battery 25"
check_rc "battery below 30% refused" 1 contribution_power_check "$p"
p=$work/power-ok; supply "$p" AC Mains online=0; supply "$p" BAT0 Battery capacity=80 status=Discharging
check_rc "battery 80% warns" 2 contribution_power_check "$p"
p=$work/power-edge; supply "$p" BAT0 Battery capacity=30 status=Discharging
check_rc "battery exactly 30% allowed" 2 contribution_power_check "$p"
p=$work/power-two; supply "$p" BAT0 Battery capacity=90 status=Discharging; supply "$p" BAT1 Battery capacity=20 status=Discharging
check "lowest battery counts" "$(power_status "$p")" "battery 20"
p=$work/power-charging; supply "$p" BAT0 Battery capacity=10 status=Charging
check "charging battery means AC" "$(power_status "$p")" "ac"
p=$work/power-mouse; supply "$p" hidpp_battery_0 Battery capacity=5 status=Discharging scope=Device
check "peripheral battery ignored" "$(power_status "$p")" "none"
check "no supplies (desktop/VM)" "$(power_status "$work/power-none")" "none"
check_rc "no supplies pass guard" 0 contribution_power_check "$work/power-none"
section "battery / AC guard"

# --- Kernel command line: shell gate and modes ---------------------------------
CMDLINE_FILE=$work/cmdline
cmdline() { printf '%s\n' "$1" > "$CMDLINE_FILE"; }
cmdline 'console=tty0 phase.mode=internet phase.nowrite=true'
check_rc "standard boot locks shell" 0 shell_unlock_required
cmdline 'console=tty0 phase.mode=internet phase.dev=1'
check_rc "phase.dev=1 opens shell" 1 shell_unlock_required
cmdline 'phase.dev=10 phase.mode=local'
check_rc "phase.dev=10 is not dev" 0 shell_unlock_required
cmdline 'xphase.dev=1'
check_rc "xphase.dev=1 is not dev" 0 shell_unlock_required
printf 'quiet\tphase.dev=1\n' > "$CMDLINE_FILE"
check_rc "tab-separated phase.dev=1" 1 shell_unlock_required
check_rc "exact unlock phrase" 0 shell_unlock_phrase_ok unlock-shell
check_rc "phrase with trailing space" 1 shell_unlock_phrase_ok "unlock-shell "
check_rc "phrase in capitals" 1 shell_unlock_phrase_ok UNLOCK-SHELL
check_rc "empty phrase" 1 shell_unlock_phrase_ok ""
cmdline 'phase.mode=private phase.nowrite=true'
check_rc "private boot" 0 is_private_boot
cmdline 'phase.mode=private phase.mode=internet'
check_rc "conflicting private+internet fails closed to private" 0 is_private_boot
check "cmdline value" "$(cmdline_value phase.nowrite)" ""
cmdline 'phase.mode=private phase.nowrite=true'
check "cmdline value" "$(cmdline_value phase.nowrite)" "true"
cmdline 'phase.mode=internet'
check_rc "internet boot not private" 1 is_private_boot
cmdline 'phase.mode=local'
check_rc "local boot not private" 1 is_private_boot
cmdline 'console=ttyS0'
check_rc "direct boot not private" 1 is_private_boot
check "absent cmdline value" "$(cmdline_value phase.mode)" ""
cmdline 'phase.mode=tails'
check_rc "unknown mode fails closed to private" 0 is_private_boot
section "shell gate and boot-mode detection"

# --- Session mode and contribution gating -------------------------------------
check "isolated" "$(session_mode_label 0 0 0 0)" "Private / Local-Only"
check "connected, no peers" "$(session_mode_label 1 0 0 0)" "Connected (Trusted Circle: 0 peers)"
check "connected, one peer" "$(session_mode_label 1 1 0 0)" "Connected (Trusted Circle: 1 peer)"
check "contributor active" "$(session_mode_label 1 3 1 1)" "Contributor (Trusted Circle WASM: ACTIVE)"
check "contributor not serving" "$(session_mode_label 1 3 1 0)" "Contributor (Trusted Circle WASM: OFF)"
check "never contributor when isolated" "$(session_mode_label 0 3 1 1)" "Private / Local-Only"
out=$(contribution_preflight 1 1 2 0); rc=$?
check "private boot refuses" "$out|$rc" "Private boot: contribution is never available.|1"
out=$(contribution_preflight 0 0 2 0); rc=$?
check "isolated refuses (no Public Pool)" "$out|$rc" "Join a Trusted Circle first ([J]). The Public Pool never receives WASM work from this node.|1"
out=$(contribution_preflight 0 1 0 0); rc=$?
check "no enrolled peer refuses" "$out|$rc" "No Trusted Circle peer is enrolled yet: pair one with [J].|1"
out=$(contribution_preflight 0 1 2 1); rc=$?
check "low battery refuses" "$out|$rc" "Battery below 30%: connect AC power first.|1"
out=$(contribution_preflight 0 1 2 2); rc=$?
check "battery warns" "$out|$rc" "Running on battery: contribution drains it faster.|0"
out=$(contribution_preflight 0 1 2 0); rc=$?
check "ready" "$out|$rc" "Ready.|0"
k1=1111111111111111111111111111111111111111111111111111111111111111
k2=2222222222222222222222222222222222222222222222222222222222222222
check "contribution request" "$(contribute_request_json "$k2" "$k1" "$k2" not-a-key)" \
    "{\"share_wasm\":true,\"circle_submitters\":[\"$k1\",\"$k2\"]}"
check_rc "request without keys refused" 5 contribute_request_json not-a-key
case $CONNECTED_DROPIN in /run/*) ;; *) check "drop-in on tmpfs" "$CONNECTED_DROPIN" "/run/..." ;; esac
case $CONTRIBUTE_FILE in /run/*) ;; *) check "request on tmpfs" "$CONTRIBUTE_FILE" "/run/..." ;; esac
check "Internet drop-in only clears LUCID_NETWORK" "$(connected_dropin_text internet | grep -v '^#')" "[Service]
Environment=LUCID_NETWORK="
check "direct-boot drop-in matches Internet" "$(connected_dropin_text '' | grep -v '^#')" "[Service]
Environment=LUCID_NETWORK="
check "Local drop-in defaults safely to LAN-focused" "$(connected_dropin_text local | grep -v '^#')" '[Service]
Environment="LUCID_NETWORK=--no-default-bootstrap --no-bootstrap-relays"'
check "Local explicit full drop-in enables Spoken Codes" "$(connected_dropin_text local full | grep -v '^#')" "[Service]
Environment=LUCID_NETWORK="
check "Local LAN-only drop-in stays on the LAN" "$(connected_dropin_text local lan | grep -v '^#')" '[Service]
Environment="LUCID_NETWORK=--no-default-bootstrap --no-bootstrap-relays"'
check_rc "Private drop-in fails closed" 1 connected_dropin_text private
check_rc "Invalid scope fails closed" 1 connected_dropin_text local bogus
check "nearby local_label extracted" "$(nearby_local_label '{"available":true,"local_label":"LUCID · A1B2-C3D4","peers":[]}')" "LUCID · A1B2-C3D4"
check "nearby local_label strips escapes" "$(nearby_local_label '{"local_label":"LUCID · \u001b[31mABCD-1234"}')" "LUCID · [31mABCD-1234"
check "nearby local_label missing" "$(nearby_local_label '{"available":true,"peers":[]}')" ""
header_block=$(grep -A1 -F 'Debian 13 Read-Only SquashFS + RAM Overlay' "$tui")
header_dim=$(printf '%s\n' "$header_block" | grep -F '$C_DIM' || true)
header_white=$(printf '%s\n' "$header_block" | grep -F '"$C_WHITE"' || true)
check "header subtitle is not dim" "$header_dim" ""
[ -n "$header_white" ] || check "header subtitle uses bright white" "missing" '$C_WHITE'
consent_blank=$(grep -nE "1\|''\)[[:space:]]*scope=full" "$tui" || true)
check "local consent never auto-accepts empty key" "$consent_blank" ""
section "session mode, contribution gate and Connected drop-in"

# --- Contracts with prepare-wasm.sh and lucidd.service -------------------------
prepare=boot/rootfs/usr/lib/phase/prepare-wasm.sh
unit=boot/rootfs/etc/systemd/system/lucidd.service
grep -Fqx "request=$CONTRIBUTE_FILE" "$prepare" || check "prepare-wasm reads the TUI request" "missing" "request=$CONTRIBUTE_FILE"
grep -q 'share=false' "$prepare" || check "prepare-wasm defaults share off" "missing" "share=false"
grep -Fqx 'Environment="LUCID_NETWORK=--no-default-bootstrap --no-bootstrap-relays --outbound-only"' "$unit" ||
    check "default boot stays zero-leak" "changed" "--no-default-bootstrap --no-bootstrap-relays --outbound-only"
for line in User=lucid RuntimeDirectoryPreserve=restart 'ExecStart=/usr/bin/lucidd --mode consume-only $LUCID_NETWORK \'; do
    grep -Fqx "$line" "$unit" || check "lucidd.service has $line" "missing" "$line"
done
# bash shows read -p prompts only on a terminal, so pin the wording here.
grep -Fq "\"Type 'unlock-shell' to open a root recovery shell (RAM-only): \" answer" "$tui" ||
    check "shell unlock prompt wording" "changed" "Type 'unlock-shell' to open a root recovery shell (RAM-only): "
# read -e enables readline, whose bindings (shell-expand-line,
# edit-and-execute-command) run commands: a root shell without unlock-shell.
readline=$(grep -nE '(^|[;&|[:space:]])read[[:space:]]([^#]*[[:space:]])?-[A-Za-z]*e' "$tui" |
    grep -vE '^[0-9]+:[[:space:]]*#')
check "no readline (read -e) prompts" "$readline" ""
# Root must not open lucid-owned files: only as_lucid may read /run/lucid.
rootreads=$(grep -nE '(cat|jq|chown|chmod|>) [^|]*"\$LUCID_RUN/' "$tui" | grep -v 'as_lucid')
check "root never opens /run/lucid files" "$rootreads" ""
# A control bearer token may only reach curl through stdin (-H @-).
leaks=$(grep -F 'Authorization' "$tui" | grep -vF "printf 'Authorization: Bearer %s\n'")
check "bearer only via stdin" "$leaks" ""
section "prepare-wasm, lucidd.service and bearer-in-argv contracts"

# --- PeerId -> Ed25519 key -----------------------------------------------------
b58enc() { # HEX -> base58 (independent of the decoder under test)
    local hex=$1 i j n=0 zeros=0 carry out=""
    local -a d
    while [ "${hex:$((zeros * 2)):2}" = 00 ]; do zeros=$((zeros + 1)); done
    for ((i = 0; i < ${#hex}; i += 2)); do
        carry=$((16#${hex:i:2}))
        for ((j = 0; j < n; j++)); do
            carry=$((d[j] * 256 + carry))
            d[j]=$((carry % 58))
            carry=$((carry / 58))
        done
        while [ "$carry" -gt 0 ]; do d[n]=$((carry % 58)); n=$((n + 1)); carry=$((carry / 58)); done
    done
    for ((i = 0; i < zeros; i++)); do out="${out}1"; done
    for ((j = n - 1; j >= 0; j--)); do out="$out${B58_ALPHABET:d[j]:1}"; done
    printf '%s' "$out"
}
# Bitcoin Core base58_encode_decode.json vectors.
while read -r hex b58; do
    check "base58 encode $hex" "$(b58enc "$hex")" "$b58"
    check "base58 decode $b58" "$(base58_decode_hex "$b58")" "$hex"
done <<'VECTORS'
61 2g
626262 a3gV
636363 aPEr
73696d706c792061206c6f6e6720737472696e67 2cFupjhnEsSn59qHXstmK2ffpLv2
00eb15231dfceb60925886b67d065299925915aeb172c06647 1NS17iag9jJgTHD1VXjvLCEnZuQ3rJDE9L
516b6fcd0f ABnLTmg
bf4f89001e670274dd 3SEo3LWLoPntC
572e4794 3EFU7m
ecac89cad93923c02321 EJDM8drfXA6uyA
10c8511e Rt5zm
00000000000000000000 1111111111
VECTORS
for bad in 0abc Oabc Iabc labc 'ab c' ''; do
    check_rc "base58 rejects [$bad]" 1 base58_decode_hex "$bad"
done
# RFC 8032 test 1 public key, wrapped as a libp2p Ed25519 PeerId at test time.
pk=d75a980182b10ab7d54bfed3c964073a0ee172f3daa62325af021a68f707511a
pid=$(b58enc "002408011220$pk")
check "Ed25519 PeerId prefix" "${pid:0:8}" "12D3KooW"
check "PeerId -> Ed25519 key" "$(peer_id_to_ed25519_hex "$pid")" "$pk"
check_rc "truncated PeerId" 1 peer_id_to_ed25519_hex "${pid%?}"
check_rc "secp256k1 PeerId" 1 peer_id_to_ed25519_hex "$(b58enc "002508021221$pk"02)"
check_rc "sha256 multihash PeerId" 1 peer_id_to_ed25519_hex "$(b58enc "1220$pk")"
check_rc "overlong PeerId" 1 peer_id_to_ed25519_hex "$pid$pid"
check "short PeerId display" "$(peer_short "$pid")" "${pid:0:8}…${pid:${#pid}-6}"
section "PeerId base58 -> Ed25519 circle_submitters key"

# --- SSE streaming chat --------------------------------------------------------
gateway=$work/gateway.sse
printf '%s\n' \
    ': keep-alive' \
    'data: {"status":"queued","position":1,"depth":2}' '' \
    'data: {"token":"Hel"}' '' \
    'data:{"token":"lo \u001b[2Jwor\u009bld"}' '' \
    'data: {"done":true,"model":"llama-3.1-8b","route":"public_pool","verification":"receipt_verified","latency_ms":812,"queue_wait_ms":0}' '' \
    > "$gateway"
printf 'data: {"token":"\\r\\n!"}\r\n' >> "$gateway"
check "gateway tokens (escapes stripped)" "$(sse_render_tokens < "$gateway")" "Hello [2Jworld
!"
check "gateway reply text" "$(sse_assistant_text "$gateway")" "Hello [2Jworld
!"
out=$(sse_receipt_footer "$gateway" 999); rc=$?
check "gateway receipt footer" "$out|$rc" "llama-3.1-8b · receipt_verified · 812ms|0"
check_rc "footer verified" 0 footer_is_receipt_verified "$out"
openai=$work/openai.sse
frame() { printf 'data: {"id":"c1","object":"chat.completion.chunk","created":1,"model":"auto","choices":[{"index":0,"delta":%s,"logprobs":null,"finish_reason":%s}]%s}\n\n' "$1" "$2" "${3:-}"; }
{
    frame '{"role":"assistant","content":""}' null
    printf ': lucid-status queued position=1\n\n'
    frame '{"content":"4"}' null
    frame '{"content":"2"}' null
    frame '{}' '"stop"' ',"x_lucid_verification":"receipt-verified"'
    printf 'data: [DONE]\n\n'
} > "$openai"
check "local tokens" "$(sse_render_tokens < "$openai")" "42"
out=$(sse_receipt_footer "$openai" 55); rc=$?
check "local receipt footer" "$out|$rc" "auto · receipt_verified · 55ms|0"
check_rc "probe answer 42" 0 reply_has_42 "$(sse_assistant_text "$openai")"
check_rc "142 is not 42" 1 reply_has_42 "142"
{ frame '{"content":"ok"}' null; frame '{}' '"stop"' ',"x_lucid_receipt_verified":true'; printf 'data: [DONE]\n'; } > "$work/legacy.sse"
check "receipt_verified flag" "$(sse_receipt_footer "$work/legacy.sse" 7)" "auto · receipt_verified · 7ms"
{ frame '{"content":"ok"}' null; frame '{}' '"length"'; printf 'data: [DONE]\n'; } > "$work/unverified.sse"
out=$(sse_receipt_footer "$work/unverified.sse" 7)
check "missing receipt is unverified" "$out" "auto · unverified · 7ms"
check_rc "unverified footer" 1 footer_is_receipt_verified "$out"
printf 'data: {"token":"partial"}\n\ndata: {"done":true,"model":"m","verification":"unverified","latency_ms":3,"error":"Public pool stream interrupted."}\n' > "$work/gwerr.sse"
out=$(sse_receipt_footer "$work/gwerr.sse" 1); rc=$?
check "gateway error frame" "$out|$rc" "Public pool stream interrupted.|1"
{ printf 'data: {"error":{"message":"No serving peer.\\u001b[2J","type":"server_error"}}\n\n'; printf 'data: [DONE]\n'; } > "$work/oaerr.sse"
out=$(sse_receipt_footer "$work/oaerr.sse" 1); rc=$?
check "local error frame" "$out|$rc" "No serving peer.[2J|1"
printf '{"error":"Invalid model, messages or prompt length."}' > "$work/body.json"
out=$(sse_receipt_footer "$work/body.json" 1); rc=$?
check "HTTP error body" "$out|$rc" "Invalid model, messages or prompt length.|1"
printf 'data: {"token":"cut"}\n' > "$work/cut.sse"
out=$(sse_receipt_footer "$work/cut.sse" 1); rc=$?
check "stream cut before receipt" "$out|$rc" "stream ended before a receipt|1"
: > "$work/empty.sse"
out=$(sse_receipt_footer "$work/empty.sse" x); rc=$?
check "empty stream" "$out|$rc" "stream ended before a receipt|1"
# Tokens reach the terminal while the stream is still open.
mkfifo "$work/live.fifo"
sse_render_tokens < "$work/live.fifo" > "$work/live.out" &
reader=$!
exec 3> "$work/live.fifo"
printf 'data: {"token":"first"}\n' >&3
i=0
while [ "$i" -lt 50 ] && [ "$(cat "$work/live.out")" != first ]; do sleep 0.1; i=$((i + 1)); done
check "token rendered before stream end" "$(cat "$work/live.out")" "first"
printf 'data: {"token":" second"}\n\ndata: [DONE]\n' >&3
exec 3>&-
wait "$reader"
check "streamed total" "$(cat "$work/live.out")" "first second"
printf 'HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nX-Lucid-Routed-Via: trusted-circle\r\n\r\n' > "$work/headers"
check "route header" "$(response_route "$work/headers")" "trusted-circle"
printf 'x-lucid-routed-via: peer\033[2J\r\n' > "$work/headers"
check "route header sanitized" "$(response_route "$work/headers")" "peer2J"
section "SSE token streaming, receipt footer and route header"

# --- Chat context ----------------------------------------------------------------
tricky='He said "hi" \ and $(touch /nonexistent) `id`
second line'
h=$(chat_history_append '[]' user "$tricky")
check "history keeps content verbatim" "$(printf '%s' "$h" | jq -r '.[0].content')" "$tricky"
check "history role" "$(printf '%s' "$h" | jq -r '.[0].role')" "user"
check "public body" "$(chat_request_body public "$h" | jq -c 'del(.messages)')" '{"model":"auto","max_tokens":1024}'
check "local body" "$(chat_request_body local "$h" | jq -c 'del(.messages)')" '{"model":"auto","max_tokens":1024,"stream":true,"store":false}'
check "probe body" "$(chat_request_body public "$h" 32 | jq -c '.max_tokens')" "32"
check_rc "unknown target" 1 chat_request_body elsewhere "$h"
h='[]'
for n in 1 2 3 4 5 6; do h=$(chat_history_append "$h" user "m$n"); done
CHAT_MAX_MESSAGES=4
check "trim by message count" "$(chat_history_trim "$h" | jq -c 'map(.content)')" '["m3","m4","m5","m6"]'
CHAT_MAX_MESSAGES=24
CHAT_MAX_CHARS=5
check "trim by characters" "$(chat_history_trim "$h" | jq -c 'map(.content)')" '["m5","m6"]'
CHAT_MAX_CHARS=1
check "trim keeps newest turn" "$(chat_history_trim "$h" | jq -c 'map(.content)')" '["m6"]'
CHAT_MAX_CHARS=24000
section "chat context (verbatim, per-target bodies, gateway limits)"

# --- Pairing helpers -------------------------------------------------------------
check "SAS grouping" "$(format_sas 123456)" "123 456"
check_rc "SAS too short" 1 format_sas 12345
check_rc "SAS not digits" 1 format_sas 12a456
check_rc "spoken code" 0 valid_spoken_code 742-coral-pine
check_rc "spoken code with spaces" 0 valid_spoken_code "742 coral pine"
check_rc "spoken code too short" 1 valid_spoken_code ab
check_rc "spoken code shell chars" 1 valid_spoken_code '742;reboot'
check_rc "spoken code too long" 1 valid_spoken_code "$(printf '%065d' 0)"
check "pair status line" \
    "$(pair_session_line '{"state":"awaiting_confirm","message":"Compare the six digits on both devices.","peer_label":"LUCID · ABCD-1234\u001b[2J"}')" \
    "awaiting_confirm · Compare the six digits on both devices. · LUCID · ABCD-1234[2J"
check "pair status without peer" "$(pair_session_line '{"state":"waiting_peer","message":"Waiting for the other device."}')" \
    "waiting_peer · Waiting for the other device."
check "code joiner, one-way" "$(pair_direction '{"mode":"pake","role":"initiator","mutual_granted":false}')" outbound
check "code inviter, one-way" "$(pair_direction '{"mode":"pake","role":"responder","mutual_granted":false}')" inbound
check "nearby initiator, one-way" "$(pair_direction '{"mode":"sas","role":"initiator","mutual_granted":false}')" inbound
check "nearby responder, one-way" "$(pair_direction '{"mode":"sas","role":"responder","mutual_granted":null}')" outbound
check "mutual wins" "$(pair_direction '{"mode":"sas","role":"initiator","mutual_granted":true}')" mutual
check "unknown role" "$(pair_direction '{"mode":"sas","role":"observer"}')" unknown
check "unparsable session" "$(pair_direction 'not json')" unknown
TUI_RUN_DIR=$work/tui
pa=testpeerA
pb=testpeerB
check "no direction recorded" "$(peer_direction_of "$pa")" unknown
record_peer_direction "$pa" outbound
record_peer_direction "$pb" inbound
record_peer_direction "$pa" mutual
check "latest direction wins" "$(peer_direction_of "$pa")|$(peer_direction_of "$pb")" "mutual|inbound"
check_rc "refuses non-base58 peer" 1 record_peer_direction 'x y' mutual
check_rc "refuses unknown direction" 1 record_peer_direction "$pa" sideways
check "directions file is private" "$(ls -ld "$TUI_RUN_DIR" | cut -c1-10)" "drwx------"
case $(nearby_unavailable_reason outbound_only) in *outbound-only*) ;; *) check "outbound-only reason" "missing" "outbound-only" ;; esac
case $(now_ms) in ''|*[!0-9]*) check "now_ms numeric" "$(now_ms)" "<digits>" ;; esac
section "pairing helpers (SAS, spoken code, status lines, direction)"

if [ "$fails" -ne 0 ]; then
    echo "tui-smoke: $fails check(s) failed" >&2
    exit 1
fi
echo "PASS tui-smoke"
