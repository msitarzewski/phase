#!/bin/sh
# Opt-in QEMU checks. Never print the raw HTTP body, control file or journal.
set -eu
export LC_ALL=C
[ "$(cat /proc/1/comm)" = systemd ]
[ "$(cut -d. -f1 /etc/debian_version)" = 13 ]
grep -q '^/dev/loop0 /run/lower squashfs ro,' /proc/mounts
grep -q '^tmpfs /run tmpfs rw,' /proc/mounts
grep -q '^overlay / overlay rw,.*lowerdir=/run/lower,upperdir=/run/upper,workdir=/run/work' /proc/mounts
[ "$(cat /sys/block/loop0/ro)" = 1 ]
[ "$(cat /sys/block/vda/ro)" = 0 ]
echo "PHASE_BOOT: Debian 13 read-only SquashFS + tmpfs overlay"
systemctl is-active --quiet lucidd.service
pid=$(systemctl show -p MainPID --value lucidd.service)
[ "$(stat -c %U "/proc/$pid")" = lucid ]
echo "PHASE_BOOT: systemd PID 1, lucidd active as lucid"
cd /run/lucid
api=http://127.0.0.1:11434/api
version=$(curl -fsS --retry 40 --retry-connrefused --retry-delay 1 --max-time 3 "$api/version" 2>/dev/null |
    jq -er '.version | select(test("^[0-9]+[.][0-9]+[.][0-9]+$"))')
[ -n "$version" ]
echo "PHASE_BOOT: $api/version $version"
cid=$(jq -er '.approved_module_cids[0]' plasm.json)
body=$(jq -nc --arg cid "$cid" '{module_cid:$cid,input_utf8:"17 25\n",max_duration_ms:5000,max_memory_bytes:16777216}')
# Pass authorization via stdin so it cannot appear in argv.
printf 'Authorization: Bearer %s\n' "$(cat control)" |
    curl -fsS --max-time 60 -H @- -H 'Content-Type: application/json' --data "$body" "$api/lucid/wasm/execute" |
    jq -e '.execution == "local" and .trust_label == "local" and .completion == "stop"
           and .exit_code == 0 and .stdout == "42" and .stderr == ""
           and .receipt_verified == true and (.receipt | type == "object")' >/dev/null
[ "$(systemctl show -p NFailedUnits --value)" = 0 ] || {
    echo "PHASE_BOOT: systemd reported failed units"
    systemctl --failed --no-legend --no-pager | awk '{print "PHASE_BOOT: failed unit " $1}'
    exit 1
}
awk '$5 != 0 || $7 != 0 {exit 1}' /sys/class/block/vda/stat
echo "PHASE_BOOT: no failed systemd units, target disk writes=0"
echo "PHASE_BOOT: local WASM 17 + 25 = 42, Receipt verified: true"
if tr ' ' '\n' < /proc/cmdline | grep -Fxq 'phase.livechat=1' &&
   ! tr ' ' '\n' < /proc/cmdline | grep -Fxq 'phase.mode=private'; then
    chat_body='{"model":"auto","messages":[{"role":"user","content":"Reply with only the number 42."}],"max_tokens":32}'
    sse=$(curl -fsS --max-time 60 -H 'Content-Type: application/json' \
        --data "$chat_body" https://chat.phasebased.net/api/gateway/chat)
    summary=$(printf '%s\n' "$sse" | sed -n 's/^data: //p' | jq -sr '
        def text: [ .[] | .token // empty ] | join("");
        (map(select(.done == true)) | last) as $done |
        select($done != null and ($done.error // null) == null) |
        select($done.verification == "receipt_verified") |
        select((text | test("(^|[^0-9])42([^0-9]|$)"))) |
        ($done.model | tostring | gsub("[^A-Za-z0-9._:/-]"; "_")) as $safe_model |
        "model=\($safe_model) gateway_reported=\($done.verification) latency_ms=\($done.latency_ms // 0) answer=42"
    ')
    [ -n "$summary" ]
    echo "PHASE_BOOT: live LUCID public chat $summary"
fi
