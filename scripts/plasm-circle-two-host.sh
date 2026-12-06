#!/usr/bin/env bash
# SPDX-License-Identifier: Apache-2.0

# Two-host Trusted Circle PLASM qualification.
#
# This host is the requester. A second host reached over SSH is the provider:
# it runs `plasmd circle serve` and this host submits jobs to it over the
# Noise-authenticated Phase live relay. Scenarios:
#
#   1. default deny        sharing off, nothing granted: refused
#   2. opt-in              grant this host's key, share on: verified receipt,
#                          output-commitment parity with a local run
#   3. unapproved module   a CID the provider never approved: refused
#   4. mid-run revocation  `circle share off` while a guest spins: failed fast
#   5. re-enable           `circle share on`: verified success again
#   6. requester cancel    signed, verified Cancelled receipt
#   7. per-peer revoke     `circle revoke --submitter`: refused
#
# Hostnames and addresses never live in git: the provider comes from
# --remote, $PHASE_CIRCLE_REMOTE_SSH, or PHASE_UBUNTU_LAPTOP_SSH in the
# gitignored .phase-fleet.local.env. Nothing is installed on either host;
# scratch state lives in temporary directories removed on exit.

set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(dirname "$SCRIPT_DIR")"
CONFIG_FILE="${PHASE_FLEET_ENV:-$REPO_ROOT/.phase-fleet.local.env}"
REMOTE="${PHASE_CIRCLE_REMOTE_SSH:-}"
REMOTE_IP=""
PORT=47101
LOCAL_ONLY=0
KEEP=0

usage() {
    cat <<'EOF'
Two-host Trusted Circle PLASM qualification (this host submits, the remote serves).

Usage:
  scripts/plasm-circle-two-host.sh [--remote SSH_TARGET] [--remote-ip IP] [--port PORT] [--keep]
  scripts/plasm-circle-two-host.sh --local

Options:
  --remote SSH_TARGET  Provider host (default: $PHASE_CIRCLE_REMOTE_SSH, else
                       PHASE_UBUNTU_LAPTOP_SSH from .phase-fleet.local.env)
  --remote-ip IP       IPv4 this host dials (default: the SSH HostName, resolved)
  --port PORT          Provider TCP listen port (default: 47101; must be reachable)
  --local              Run both roles on this host over loopback
  --keep               Keep scratch directories for inspection
  -h, --help           Show this help

The provider needs either the same OS/arch as this host (the local binary is
copied) or a Rust toolchain (this checkout is built there with cargo).
EOF
}

while [[ $# -gt 0 ]]; do
    case "$1" in
        --remote) REMOTE="$2"; shift 2 ;;
        --remote-ip) REMOTE_IP="$2"; shift 2 ;;
        --port) PORT="$2"; shift 2 ;;
        --local) LOCAL_ONLY=1; shift ;;
        --keep) KEEP=1; shift ;;
        -h|--help) usage; exit 0 ;;
        *) echo "ERROR: unknown argument: $1" >&2; usage >&2; exit 1 ;;
    esac
done

log() { printf '[circle] %s\n' "$*" >&2; }
die() { printf '[circle] ERROR: %s\n' "$*" >&2; exit 1; }

json_get() {
    # Parse only this script's own plasmd output; no network data is executed.
    python3 -I -c 'import json, sys
value = json.loads(sys.argv[1])
for key in sys.argv[2].split("."):
    value = value[key] if not isinstance(value, list) else value[int(key)]
print(value if not isinstance(value, bool) else str(value).lower())' "$1" "$2"
}

command -v python3 >/dev/null || die "python3 is required to read plasmd JSON output"

if [[ "$LOCAL_ONLY" -eq 1 ]]; then
    REMOTE=""
    REMOTE_IP="127.0.0.1"
else
    if [[ -z "$REMOTE" && -f "$CONFIG_FILE" ]]; then
        # shellcheck source=/dev/null
        source "$CONFIG_FILE"
        REMOTE="${PHASE_UBUNTU_LAPTOP_SSH:-}"
    fi
    [[ -n "$REMOTE" ]] || die "no provider host: pass --remote, set PHASE_CIRCLE_REMOTE_SSH, or use --local"
    if [[ -z "$REMOTE_IP" ]]; then
        host="$(ssh -G "$REMOTE" | awk '/^hostname /{print $2; exit}')"
        REMOTE_IP="$(python3 -I -c 'import socket, sys; print(socket.gethostbyname(sys.argv[1]))' "$host")" \
            || die "could not resolve the provider; pass --remote-ip"
    fi
fi

# Run one shell command line on the provider.
remote_sh() {
    if [[ "$LOCAL_ONLY" -eq 1 ]]; then
        bash -c "$1"
    else
        ssh -o BatchMode=yes "$REMOTE" "bash -lc $(printf '%q' "$1")"
    fi
}

log "building plasmd on this host"
(cd "$REPO_ROOT" && cargo build --release --locked -p plasm --bin plasmd >&2)
LBIN="$REPO_ROOT/target/release/plasmd"
LDIR="$(mktemp -d "${TMPDIR:-/tmp}/phase-circle-local.XXXXXX")"
# shellcheck disable=SC2016  # expanded on the provider
RDIR="$(remote_sh 'mktemp -d "${TMPDIR:-/tmp}/phase-circle-remote.XXXXXX"')"
[[ -n "$RDIR" ]] || die "could not create provider scratch directory"

cleanup() {
    set +e
    remote_sh "if [ -f '$RDIR/serve.pid' ]; then kill \$(cat '$RDIR/serve.pid') 2>/dev/null; fi" >/dev/null 2>&1
    if [[ "$KEEP" -eq 1 ]]; then
        log "kept scratch: local $LDIR, provider $RDIR"
    else
        remote_sh "rm -rf '$RDIR'" >/dev/null 2>&1
        rm -rf "$LDIR"
    fi
}
trap cleanup EXIT

if [[ "$LOCAL_ONLY" -eq 1 ]]; then
    RBIN="$LBIN"
elif [[ "$(remote_sh 'uname -sm')" == "$(uname -sm)" ]]; then
    log "provider matches this platform: copying the binary"
    scp -q -o BatchMode=yes "$LBIN" "$REMOTE:$RDIR/plasmd"
    RBIN="$RDIR/plasmd"
else
    log "provider platform differs: building this checkout there (first run takes minutes)"
    # Expanded on the provider, not here.
    # shellcheck disable=SC2016
    RSRC='${XDG_CACHE_HOME:-$HOME/.cache}/phase-plasm-circle-src'
    (cd "$REPO_ROOT" && git ls-files -z --cached --others --exclude-standard -- . ':!*.profraw' \
        | tar --null -T - -czf -) \
        | remote_sh "mkdir -p $RSRC && tar -xzf - -C $RSRC"
    remote_sh "cd $RSRC && cargo build --release --locked -p plasm --bin plasmd >&2"
    RBIN="$(remote_sh "cd $RSRC && pwd")/target/release/plasmd"
fi

PASSED=0
FAILED=0
pass() { PASSED=$((PASSED + 1)); log "PASS  $*"; }
fail() { FAILED=$((FAILED + 1)); log "FAIL  $*"; }

# --- identities and identical fixtures on both hosts ----------------------
PROVIDER_PUB="$(json_get "$(remote_sh "'$RBIN' circle id --identity '$RDIR/provider.key'")" pubkey)"
REQUESTER_PUB="$(json_get "$("$LBIN" circle id --identity "$LDIR/requester.key")" pubkey)"
REMOTE_FIXTURES="$(remote_sh "'$RBIN' circle fixtures --out '$RDIR/fixtures'")"
LOCAL_FIXTURES="$("$LBIN" circle fixtures --out "$LDIR/fixtures")"
SUM_CID="$(json_get "$LOCAL_FIXTURES" sum.cid)"
SPIN_CID="$(json_get "$LOCAL_FIXTURES" spin.cid)"
ECHO_CID="$(json_get "$LOCAL_FIXTURES" echo.cid)"
[[ "$(json_get "$REMOTE_FIXTURES" sum.cid)" == "$SUM_CID" ]] \
    || die "fixture CIDs differ between hosts"

# The provider approves sum and spin only. echo stays unapproved. Sharing is
# off and no circle peer is granted yet.
remote_sh "'$RBIN' circle grant --config '$RDIR/plasm.json' --artifacts '$RDIR/artifacts' \
    --identity '$RDIR/provider.key' \
    --module '$RDIR/fixtures/sum.wasm' --module '$RDIR/fixtures/spin.wasm'" >/dev/null

remote_sh "nohup '$RBIN' circle serve --config '$RDIR/plasm.json' --artifacts '$RDIR/artifacts' \
    --identity '$RDIR/provider.key' --listen /ip4/0.0.0.0/tcp/$PORT \
    > '$RDIR/serve.json' 2> '$RDIR/serve.log' < /dev/null & echo \$! > '$RDIR/serve.pid'"
SERVE=""
for _ in $(seq 1 100); do
    SERVE="$(remote_sh "cat '$RDIR/serve.json' 2>/dev/null")"
    [[ -n "$SERVE" ]] && break
    sleep 0.1
done
[[ -n "$SERVE" ]] || { remote_sh "cat '$RDIR/serve.log'" >&2; die "provider did not start"; }
PEER="/ip4/$REMOTE_IP/tcp/$PORT/p2p/$(json_get "$SERVE" peer_id)"
log "provider up; requester dials it on port $PORT"

# submit OUTFILE ARGS... (stdin is the job input); echoes the exit code.
submit() {
    local out="$1"; shift
    local code=0
    "$LBIN" circle submit --peer "$PEER" --identity "$LDIR/requester.key" "$@" \
        > "$out" 2>> "$LDIR/submit.log" || code=$?
    echo "$code"
}
expect() {
    # expect NAME WANT_CODE GOT_CODE OUTFILE [JSON_KEY WANT_VALUE]...
    local name="$1" want="$2" got="$3" out="$4"; shift 4
    if [[ "$got" != "$want" ]]; then
        fail "$name (exit $got, wanted $want): $(cat "$out" 2>/dev/null)"
        return
    fi
    while [[ $# -ge 2 ]]; do
        local value
        value="$(json_get "$(cat "$out")" "$1" 2>/dev/null || true)"
        if [[ "$value" != "$2" ]]; then
            fail "$name ($1 = '$value', wanted '$2')"
            return
        fi
        shift 2
    done
    pass "$name"
}
reload() { sleep 1; }  # `circle serve` re-reads its config every 250 ms

# 1. Default deny.
code="$(printf '19 23' | submit "$LDIR/1.json" --module-cid "$SUM_CID")"
# Refused exactly like a peer without a grant, so sharing state stays private.
expect "1 default deny" 2 "$code" "$LDIR/1.json" \
    reason "submitter not authorized or signer does not match delivering peer"

# 2. Explicit opt-in: grant this host's key, then share.
remote_sh "'$RBIN' circle grant --config '$RDIR/plasm.json' --submitter '$REQUESTER_PUB'" >/dev/null
remote_sh "'$RBIN' circle share --config '$RDIR/plasm.json' on" >/dev/null
reload
code="$(printf '19 23' | submit "$LDIR/2.json" --module-cid "$SUM_CID" --parity "$LDIR/fixtures/sum.wasm")"
expect "2 opt-in verified receipt + commitment parity" 0 "$code" "$LDIR/2.json" \
    outcome succeeded stdout 42 worker_pubkey "$PROVIDER_PUB" parity.matches true

# 3. A module the provider never approved.
code="$(printf 'hi' | submit "$LDIR/3.json" --module-cid "$ECHO_CID")"
expect "3 unapproved module refused" 2 "$code" "$LDIR/3.json" reason "WASM module not approved"

# 4. Operator turns sharing off while a guest spins.
( code="$(submit "$LDIR/4.json" --module-cid "$SPIN_CID" --max-duration-ms 60000 < /dev/null)"
  echo "$code" > "$LDIR/4.code" ) &
SPIN_JOB=$!
# Revoke only once the provider reports the guest running (counts only).
for _ in $(seq 1 150); do
    remote_sh "grep -q '\"active_jobs\":1' '$RDIR/serve.log'" && break
    sleep 0.1
done
started=$SECONDS
remote_sh "'$RBIN' circle share --config '$RDIR/plasm.json' off" >/dev/null
wait "$SPIN_JOB"
elapsed=$((SECONDS - started))
expect "4 mid-run revocation (${elapsed}s)" 3 "$(cat "$LDIR/4.code")" "$LDIR/4.json" \
    reason "Trusted Circle WASM authorization revoked by operator"
[[ "$elapsed" -le 10 ]] || fail "4 revocation took ${elapsed}s"

# 5. Re-enable recovers on the same CPU pool.
remote_sh "'$RBIN' circle share --config '$RDIR/plasm.json' on" >/dev/null
reload
code="$(printf '40 2' | submit "$LDIR/5.json" --module-cid "$SUM_CID")"
expect "5 re-enable recovery" 0 "$code" "$LDIR/5.json" outcome succeeded stdout 42

# 6. Requester cancels: the receipt is still signed and verified.
code="$(submit "$LDIR/6.json" --module-cid "$SPIN_CID" --max-duration-ms 60000 --cancel-after-ms 1500 < /dev/null)"
expect "6 requester cancel" 4 "$code" "$LDIR/6.json" status verified outcome cancelled

# 7. Withdraw this host's grant.
remote_sh "'$RBIN' circle revoke --config '$RDIR/plasm.json' --submitter '$REQUESTER_PUB'" >/dev/null
reload
code="$(printf '1 2' | submit "$LDIR/7.json" --module-cid "$SUM_CID")"
expect "7 per-peer revoke refused" 2 "$code" "$LDIR/7.json" status refused

log "provider log (metadata only):"
remote_sh "cat '$RDIR/serve.log'" | sed 's/^/[provider] /' >&2 || true
log "result: $PASSED passed, $FAILED failed"
[[ "$FAILED" -eq 0 ]]
