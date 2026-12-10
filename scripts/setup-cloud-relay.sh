#!/usr/bin/env bash
# SPDX-License-Identifier: Apache-2.0

# One-command operator setup for a dedicated LUCID Cloud Relay (Linux x86_64/ARM64
# with a direct static public IPv4).
#
# Security & isolation:
#   - NEVER runs `lucidd` as root. If invoked as root (typical on fresh VPS
#     droplets), creates a locked-down unprivileged `lucid` service user
#     (`/usr/sbin/nologin`, zero sudo) and installs a sandboxed systemd unit
#     (`User=lucid`, `NoNewPrivileges=true`, `ProtectSystem=strict`,
#     `ProtectHome=read-only`, `MemoryDenyWriteExecute=true`).
#   - Verifies the downloaded release archive against SHA256SUMS.txt fail-closed.
#   - Opens ONLY the configured inbound TCP relay port in ufw (leaves other
#     services, SSH, Caddy, and Tailscale untouched).
#   - Rejects loopback, RFC1918, and Tailscale CGNAT (100.64.0.0/10) IPs.
#   - Optional `--enable-web-gateway` (root only, default OFF) adds a separate,
#     sandboxed `lucidd-web-gateway.service` on 127.0.0.1:8788 running its own
#     copy of the binary (`lucidd-webgw`) with an in-memory ephemeral identity,
#     a private HOME, and no access to the relay's identity.key. Relay-only
#     installs are unchanged. Guide: docs/community-infrastructure.md

set -euo pipefail

REPO="${PHASE_RELEASE_REPO:-msitarzewski/phase}"
TAG="${PHASE_RELEASE_TAG:-latest}"
INCLUDE_PRERELEASE=0
PUBLIC_IP=""
RELAY_PORT=4001
SKIP_FIREWALL=0
ENABLE_ONION=0
REINIT_IDENTITY=0
ENABLE_WEB_GATEWAY=0
PREFIX="${HOME}/.local"
SERVICE_USER="lucid"
# Web gateway (only used with --enable-web-gateway). The gateway's own loopback
# HTTP API must not collide with the relay's 127.0.0.1:11434.
WEB_GATEWAY_LISTEN="127.0.0.1:8788"
WEB_GATEWAY_API_PORT=11436
WEB_GATEWAY_STATE_DIR="/var/lib/lucidd-webgw"

usage() {
    cat <<'EOF'
Set up a LUCID Cloud Relay on a Linux host with a static public IPv4.

Usage:
  scripts/setup-cloud-relay.sh [OPTIONS]

Options:
  --ip IPV4             Static public IPv4 address (auto-detected if omitted)
  --tag TAG             GitHub Release tag to install or 'latest' (default: latest stable)
  --prerelease          Allow prerelease / release-candidate tags when --tag is 'latest'
  --repo OWNER/REPO     GitHub repository (default: msitarzewski/phase)
  --port PORT           Relay TCP port: 4001 (default) or 443
  --prefix DIR          Install prefix for bin/lucidd (non-root mode, default: ~/.local)
  --no-firewall         Skip adding the relay TCP rule to ufw
  --enable-onion        Also expose the relay as a Tor v3 .onion hidden service (requires root + tor)
  --reinit-identity     Allow minting a new relay identity when existing relay config/unit lacks identity.key
  --enable-web-gateway  Also install a separate sandboxed lucidd-web-gateway.service (consume-only,
                        ephemeral identity, 127.0.0.1:8788) behind your own HTTPS proxy (requires root)
  -h, --help            Show this help
EOF
}

while [[ $# -gt 0 ]]; do
    case "$1" in
        --ip) PUBLIC_IP="$2"; shift 2 ;;
        --tag) TAG="$2"; shift 2 ;;
        --prerelease) INCLUDE_PRERELEASE=1; shift ;;
        --repo) REPO="$2"; shift 2 ;;
        --port) RELAY_PORT="$2"; shift 2 ;;
        --prefix) PREFIX="$2"; shift 2 ;;
        --no-firewall) SKIP_FIREWALL=1; shift ;;
        --enable-onion) ENABLE_ONION=1; shift ;;
        --reinit-identity) REINIT_IDENTITY=1; shift ;;
        --enable-web-gateway) ENABLE_WEB_GATEWAY=1; shift ;;
        -h|--help) usage; exit 0 ;;
        *) echo "ERROR: unknown argument: $1" >&2; usage >&2; exit 1 ;;
    esac
done

guard_relay_identity_reprovision() {
    local identity_file="$1"
    local env_file="$2"
    local unit_file="$3"
    if [[ ! -f "$identity_file" && ( -f "$env_file" || -f "$unit_file" ) && "$REINIT_IDENTITY" -ne 1 ]]; then
        echo "ERROR: existing relay configuration ($env_file or $unit_file) found, but identity key $identity_file is missing." >&2
        echo "Refusing to silently generate a new relay PeerId on reprovision." >&2
        echo "Restore $identity_file from backup or re-run with --reinit-identity to rotate intentionally." >&2
        exit 1
    fi
}

# Opt-in stateless Public Pool web chat gateway (root mode only). Runs from a
# separate binary copy so relay and gateway upgrades stay decoupled, with an
# ephemeral in-memory identity and a private HOME; the relay's
# ${SVC_HOME}/.config (including identity.key) is made inaccessible to it.
install_web_gateway() {
    local gw_bin="${SVC_PREFIX}/bin/lucidd-webgw"
    local gw_unit="/etc/systemd/system/lucidd-web-gateway.service"

    echo ""
    echo "==> Installing decoupled web gateway binary ${gw_bin}..."
    install -m 0755 -o "$SERVICE_USER" -g "$SERVICE_USER" "${SVC_PREFIX}/bin/lucidd" "${gw_bin}.new"
    mv -f "${gw_bin}.new" "$gw_bin"

    # The gateway's node.toml only opts into consuming the Public Pool. It
    # never provides, shares, or clusters. Existing operator edits are kept.
    # Security: root creates only the top-level /var/lib/lucidd-webgw directory
    # (refusing symlinks); all subpaths and node.toml are created as the
    # unprivileged service user with symlink checks + noclobber so a compromised
    # gateway process cannot trick root into chown/writing outside its state dir.
    if [[ -L "$WEB_GATEWAY_STATE_DIR" ]]; then
        echo "ERROR: ${WEB_GATEWAY_STATE_DIR} must not be a symlink." >&2
        exit 1
    fi
    install -d -m 0700 -o "$SERVICE_USER" -g "$SERVICE_USER" "$WEB_GATEWAY_STATE_DIR"
    runuser -u "$SERVICE_USER" -- sh -s -- "$WEB_GATEWAY_STATE_DIR" <<'EOSU'
set -eu
umask 077
state_dir="$1"
cfg_parent="${state_dir}/.config"
cfg_dir="${cfg_parent}/lucidd"
node_toml="${cfg_dir}/node.toml"
for p in "$state_dir" "$cfg_parent" "$cfg_dir" "$node_toml"; do
    if [ -L "$p" ]; then
        echo "ERROR: refusing symlink inside gateway state directory: $p" >&2
        exit 1
    fi
done
mkdir -p "$cfg_dir"
chmod 0700 "$cfg_parent" "$cfg_dir"
if [ ! -e "$node_toml" ]; then
    set -C
    cat > "$node_toml" <<'EOTOML'
# Managed by setup-cloud-relay.sh (--enable-web-gateway).
# Consume-only: whole-model text chats from the opt-in Public Pool.
schema = 1
public_consume_enabled = true
EOTOML
    chmod 0600 "$node_toml"
elif [ ! -f "$node_toml" ]; then
    echo "ERROR: ${node_toml} exists and is not a regular file." >&2
    exit 1
elif ! grep -Eq '^[[:space:]]*public_consume_enabled[[:space:]]*=[[:space:]]*true' "$node_toml"; then
    echo "WARNING: ${node_toml} does not set public_consume_enabled = true; the gateway will find no providers." >&2
fi
EOSU

    cat > "$gw_unit" <<EOF
[Unit]
Description=lucidd — stateless Public Pool web chat gateway (consume-only, ephemeral identity)
Documentation=https://github.com/msitarzewski/phase/blob/main/docs/community-infrastructure.md
After=network-online.target
Wants=network-online.target
StartLimitIntervalSec=600
StartLimitBurst=20

[Service]
Type=simple
User=${SERVICE_USER}
Group=${SERVICE_USER}
UMask=0077
# Private HOME: node.toml + seeded policy.toml only. No identity, no prompts.
StateDirectory=lucidd-webgw
StateDirectoryMode=0700
Environment=HOME=${WEB_GATEWAY_STATE_DIR}
Environment=LUCIDD_HOST=127.0.0.1
Environment=LUCIDD_PORT=${WEB_GATEWAY_API_PORT}
Environment=RUST_LOG=warn
ExecStart=${gw_bin} --mode consume-only --ephemeral-identity --web-gateway-listen ${WEB_GATEWAY_LISTEN} --web-gateway-trusted-proxy 127.0.0.1
Restart=on-failure
RestartSec=5
StandardOutput=journal
StandardError=journal
SyslogIdentifier=lucidd-webgw
LimitNOFILE=65536
TasksMax=512
MemoryMax=1G
CPUQuota=200%
CapabilityBoundingSet=
NoNewPrivileges=true
PrivateTmp=true
PrivateDevices=true
ProtectSystem=strict
ProtectHome=read-only
# The relay's config and identity.key are invisible to the gateway.
InaccessiblePaths=-${SVC_HOME}/.config
ProtectKernelTunables=true
ProtectKernelModules=true
ProtectKernelLogs=true
ProtectControlGroups=true
RestrictSUIDSGID=true
RestrictRealtime=true
RestrictNamespaces=true
LockPersonality=true
MemoryDenyWriteExecute=true

[Install]
WantedBy=multi-user.target
EOF
    chmod 0644 "$gw_unit"

    echo "==> Enabling and starting sandboxed lucidd-web-gateway.service (User=${SERVICE_USER}, ${WEB_GATEWAY_LISTEN})..."
    systemctl daemon-reload
    systemctl enable --now lucidd-web-gateway.service
    systemctl restart lucidd-web-gateway.service

    local code="000"
    for _ in $(seq 1 30); do
        code="$(curl -s -o /dev/null -w '%{http_code}' --max-time 3 "http://${WEB_GATEWAY_LISTEN}/api/gateway/health" 2>/dev/null || true)"
        if [[ -n "$code" && "$code" != "000" ]]; then
            break
        fi
        sleep 1
    done
    echo ""
    systemctl --no-pager status lucidd-web-gateway.service | head -n 12 || true
    echo ""
    if [[ "$code" == "200" ]]; then
        echo "Web gateway is UP on http://${WEB_GATEWAY_LISTEN} (health 200)."
    elif [[ -n "$code" && "$code" != "000" ]]; then
        echo "Web gateway is listening on http://${WEB_GATEWAY_LISTEN} (health HTTP ${code}: public pool catalog not reachable yet; recheck in a minute)."
    else
        echo "WARNING: web gateway did not answer on ${WEB_GATEWAY_LISTEN} within 30s. Inspect with:" >&2
        echo "  journalctl -u lucidd-web-gateway.service -n 80 --no-pager" >&2
    fi
    cat <<EOF

================================================================
Next: publish the gateway over HTTPS with Caddy (replace chat.example.org
with a domain whose A/AAAA record points at ${PUBLIC_IP}):

chat.example.org {
	# No 'encode' directive: compression would buffer SSE token streams.
	# No 'log' directive: Caddy keeps no access log unless you add one.
	header {
		Strict-Transport-Security "max-age=31536000"
		-Server
	}
	reverse_proxy ${WEB_GATEWAY_LISTEN} {
		flush_interval -1
	}
}

Caddy replaces any client-supplied X-Forwarded-For with the real client IP,
which the gateway reads because it trusts 127.0.0.1 as its proxy.
Open 80/tcp and 443/tcp for Caddy yourself (this script never does).

Upgrade the gateway alone: install a verified lucidd as ${gw_bin} and
'systemctl restart lucidd-web-gateway'. Relay upgrades never touch it, and
the gateway never reads or writes ${IDENTITY_FILE}.
Guide: docs/community-infrastructure.md
================================================================
EOF
}

case "$RELAY_PORT" in
    4001|443) ;;
    *)
        echo "ERROR: --port must be 4001 or 443." >&2
        exit 1
        ;;
esac

if [[ "$(uname -s)" != "Linux" ]]; then
    echo "ERROR: Cloud Relay setup must run on Linux." >&2
    exit 1
fi

if [[ "$RELAY_PORT" -eq 443 && "$(id -u)" -ne 0 ]]; then
    echo "ERROR: --port 443 requires root setup so systemd can grant only CAP_NET_BIND_SERVICE to the unprivileged User=lucid process." >&2
    exit 1
fi

if [[ "$ENABLE_ONION" -eq 1 ]]; then
    if [[ "$(id -u)" -ne 0 ]]; then
        echo "ERROR: --enable-onion requires root setup to configure Tor's HiddenServiceDir." >&2
        exit 1
    fi
    if ! command -v tor >/dev/null 2>&1; then
        echo "ERROR: --enable-onion requires the 'tor' package. Install it (e.g. 'apt update && apt install -y tor') and re-run." >&2
        exit 1
    fi
fi

if [[ "$ENABLE_WEB_GATEWAY" -eq 1 && "$(id -u)" -ne 0 ]]; then
    echo "ERROR: --enable-web-gateway requires root setup so the gateway runs as a separate sandboxed system service under the unprivileged '${SERVICE_USER}' user." >&2
    exit 1
fi

is_public_ipv4() {
    local ip="$1"
    [[ "$ip" =~ ^([0-9]{1,3}\.){3}[0-9]{1,3}$ ]] || return 1
    local o1 o2 o3 o4
    IFS='.' read -r o1 o2 o3 o4 <<< "$ip"
    for oct in "$o1" "$o2" "$o3" "$o4"; do
        (( oct >= 0 && oct <= 255 )) || return 1
    done
    # Reject loopback (127/8), RFC1918 (10/8, 172.16/12, 192.168/16),
    # link-local (169.254/16), CGNAT/Tailscale (100.64/10), and 0/8.
    (( o1 == 0 || o1 == 10 || o1 == 127 )) && return 1
    (( o1 == 169 && o2 == 254 )) && return 1
    (( o1 == 172 && o2 >= 16 && o2 <= 31 )) && return 1
    (( o1 == 192 && o2 == 168 )) && return 1
    (( o1 == 100 && o2 >= 64 && o2 <= 127 )) && return 1
    return 0
}

if [[ -z "$PUBLIC_IP" ]]; then
    if command -v ip >/dev/null 2>&1; then
        CANDIDATE="$(ip -4 -o addr show scope global 2>/dev/null | awk '!/tailscale|docker|br-|veth/ { split($4, a, "/"); print a[1] }' | head -n 1 || true)"
        if [[ -n "$CANDIDATE" ]] && is_public_ipv4 "$CANDIDATE"; then
            PUBLIC_IP="$CANDIDATE"
        fi
    fi
    if [[ -z "$PUBLIC_IP" ]]; then
        CANDIDATE="$(curl -4 -fsSL --max-time 5 https://ifconfig.me/ip 2>/dev/null | tr -d '[:space:]' || true)"
        if [[ -n "$CANDIDATE" ]] && is_public_ipv4 "$CANDIDATE"; then
            PUBLIC_IP="$CANDIDATE"
        fi
    fi
fi

if [[ -z "$PUBLIC_IP" ]] || ! is_public_ipv4 "$PUBLIC_IP"; then
    echo "ERROR: Could not confirm a valid public IPv4 address. Pass it explicitly with --ip <PUBLIC_IPV4>." >&2
    exit 1
fi

echo "==> Setting up LUCID Cloud Relay (${TAG}) on public IPv4 ${PUBLIC_IP}:${RELAY_PORT}"

# Locate or download install-lucid.sh once.
TMP_INSTALLER=""
cleanup() {
    if [[ -n "$TMP_INSTALLER" ]]; then
        rm -f "$TMP_INSTALLER"
    fi
}
trap cleanup EXIT

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]:-$0}")" 2>/dev/null && pwd || true)"
if [[ -n "$SCRIPT_DIR" && -f "$SCRIPT_DIR/install-lucid.sh" ]]; then
    INSTALLER="$SCRIPT_DIR/install-lucid.sh"
else
    TMP_INSTALLER="$(mktemp)"
    SCRIPT_REF="$TAG"
    if [[ "$SCRIPT_REF" == "latest" ]]; then
        SCRIPT_REF="main"
    fi
    curl -fsSL --proto '=https' --tlsv1.2 \
        "https://raw.githubusercontent.com/${REPO}/${SCRIPT_REF}/scripts/install-lucid.sh" \
        -o "$TMP_INSTALLER"
    chmod 0755 "$TMP_INSTALLER"
    INSTALLER="$TMP_INSTALLER"
fi

INSTALLER_EXTRA_ARGS=()
if [[ "$INCLUDE_PRERELEASE" -eq 1 ]]; then
    INSTALLER_EXTRA_ARGS+=(--prerelease)
fi

if [[ "$(id -u)" -eq 0 ]]; then
    # Root mode: create dedicated unprivileged service user `lucid` (never runs lucidd as root).
    if ! id -u "$SERVICE_USER" >/dev/null 2>&1; then
        echo "==> Creating unprivileged service account '${SERVICE_USER}' (no login shell, no sudo)..."
        useradd --system --create-home --home-dir "/home/${SERVICE_USER}" --shell /usr/sbin/nologin "$SERVICE_USER"
    fi
    SVC_HOME="$(getent passwd "$SERVICE_USER" | cut -d: -f6)"
    SVC_PREFIX="${SVC_HOME}/.local"
    chmod 0750 "$SVC_HOME"

    # Install binary as unprivileged user (SHA-256 verified fail-closed).
    # `cd` out of `/root` first so `find` inside the installer can restore cwd.
    PRERELEASE_ARG=""
    if [[ "$INCLUDE_PRERELEASE" -eq 1 ]]; then
        PRERELEASE_ARG=" --prerelease"
    fi
    su -s /bin/bash "$SERVICE_USER" -c \
        "cd $(printf '%q' "$SVC_HOME") && bash $(printf '%q' "$INSTALLER") --repo $(printf '%q' "$REPO") --tag $(printf '%q' "$TAG") --prefix $(printf '%q' "$SVC_PREFIX")${PRERELEASE_ARG}"

    install -d -m 0700 -o "$SERVICE_USER" -g "$SERVICE_USER" "${SVC_HOME}/.config/lucidd" "${SVC_HOME}/.config/phase"
    IDENTITY_FILE="${SVC_HOME}/.config/phase/identity.key"
    ENV_FILE="${SVC_HOME}/.config/lucidd/infrastructure.env"
    UNIT_FILE="/etc/systemd/system/lucidd-relay.service"
    guard_relay_identity_reprovision "$IDENTITY_FILE" "$ENV_FILE" "$UNIT_FILE"
    if "${SVC_PREFIX}/bin/lucidd" init-identity --help >/dev/null 2>&1; then
        su -s /bin/bash "$SERVICE_USER" -c \
            "HOME=$(printf '%q' "$SVC_HOME") $(printf '%q' "${SVC_PREFIX}/bin/lucidd") init-identity"
    fi
    cat > "$ENV_FILE" <<EOF
# Configured by setup-cloud-relay.sh
LUCIDD_EXTERNAL_ADDRESS=/ip4/${PUBLIC_IP}/tcp/${RELAY_PORT}
LUCIDD_LIBP2P_PORT=${RELAY_PORT}
EOF
    chown "${SERVICE_USER}:${SERVICE_USER}" "$ENV_FILE"
    chmod 0600 "$ENV_FILE"

    UNIT_FILE="/etc/systemd/system/lucidd-relay.service"
    BIND_CAPABILITIES=""
    if [[ "$RELAY_PORT" -eq 443 ]]; then
        BIND_CAPABILITIES=$'AmbientCapabilities=CAP_NET_BIND_SERVICE\nCapabilityBoundingSet=CAP_NET_BIND_SERVICE'
    fi
    cat > "$UNIT_FILE" <<EOF
[Unit]
Description=lucidd — bounded Phase relay/AutoNAT infrastructure node
Documentation=https://github.com/msitarzewski/phase
After=network-online.target
Wants=network-online.target
StartLimitIntervalSec=600
StartLimitBurst=20

[Service]
Type=simple
User=${SERVICE_USER}
Group=${SERVICE_USER}
UMask=0077
Environment=LUCIDD_LIBP2P_PORT=${RELAY_PORT}
Environment=LUCIDD_PORT=11434
Environment=LUCIDD_HOST=127.0.0.1
Environment=RUST_LOG=info,phase_net=info,lucidd=info
EnvironmentFile=${ENV_FILE}
ExecStart=${SVC_PREFIX}/bin/lucidd --mode infrastructure --libp2p-port \${LUCIDD_LIBP2P_PORT} --external-address \${LUCIDD_EXTERNAL_ADDRESS}
Restart=on-failure
RestartSec=5
StandardOutput=journal
StandardError=journal
SyslogIdentifier=lucidd
LimitNOFILE=65536
TasksMax=512
MemoryMax=1G
CPUQuota=200%
${BIND_CAPABILITIES}
NoNewPrivileges=true
PrivateTmp=true
PrivateDevices=true
ProtectSystem=strict
ProtectHome=read-only
ReadWritePaths=${SVC_HOME}/.config/lucidd ${SVC_HOME}/.config/phase
ProtectKernelTunables=true
ProtectKernelModules=true
ProtectKernelLogs=true
ProtectControlGroups=true
RestrictSUIDSGID=true
RestrictRealtime=true
RestrictNamespaces=true
LockPersonality=true
MemoryDenyWriteExecute=true

[Install]
WantedBy=multi-user.target
EOF
    chmod 0644 "$UNIT_FILE"

    if [[ "$SKIP_FIREWALL" -eq 0 ]] && command -v ufw >/dev/null 2>&1; then
        if ufw status 2>/dev/null | grep -qi '^Status: active'; then
            echo "==> Allowing inbound TCP ${RELAY_PORT} in ufw (leaving other services, SSH, Caddy, and Tailscale untouched)..."
            ufw allow "${RELAY_PORT}/tcp" comment "LUCID libp2p relay"
        fi
    fi

    echo "==> Enabling and starting sandboxed lucidd-relay.service (User=${SERVICE_USER})..."
    systemctl daemon-reload
    systemctl enable --now lucidd-relay.service
    systemctl restart lucidd-relay.service
    JOURNAL_CMD=(journalctl -u lucidd-relay.service -n 80 --no-pager)
    STATUS_CMD=(systemctl --no-pager status lucidd-relay.service)
else
    IDENTITY_FILE="${HOME}/.config/phase/identity.key"
    guard_relay_identity_reprovision \
        "$IDENTITY_FILE" \
        "${HOME}/.config/lucidd/infrastructure.env" \
        "${HOME}/.config/systemd/user/lucidd-relay.service"
    bash "$INSTALLER" --repo "$REPO" --tag "$TAG" --prefix "$PREFIX" "${INSTALLER_EXTRA_ARGS[@]}" --setup-relay "$PUBLIC_IP"
    if "${PREFIX}/bin/lucidd" init-identity --help >/dev/null 2>&1; then
        "${PREFIX}/bin/lucidd" init-identity
    fi

    if [[ "$SKIP_FIREWALL" -eq 0 ]] && command -v ufw >/dev/null 2>&1; then
        if sudo ufw status 2>/dev/null | grep -qi '^Status: active'; then
            echo "==> Allowing inbound TCP ${RELAY_PORT} in ufw (leaving other services, SSH, Caddy, and Tailscale untouched)..."
            sudo ufw allow "${RELAY_PORT}/tcp" comment "LUCID libp2p relay"
        fi
    fi

    echo "==> Enabling user linger and starting lucidd-relay.service..."
    sudo loginctl enable-linger "$USER"
    systemctl --user daemon-reload
    systemctl --user enable --now lucidd-relay.service
    systemctl --user restart lucidd-relay.service
    JOURNAL_CMD=(journalctl --user -u lucidd-relay.service -n 80 --no-pager)
    STATUS_CMD=(systemctl --user --no-pager status lucidd-relay.service)
fi

echo "==> Waiting for relay PeerId..."
PEER_ID=""
for _ in $(seq 1 15); do
    PEER_ID="$("${JOURNAL_CMD[@]}" 2>/dev/null \
        | grep -E 'Local peer ID:|local_peer_id=' \
        | grep -oE '12D3KooW[1-9A-HJ-NP-Za-km-z]{40,60}' | tail -n 1 || true)"
    if [[ -n "$PEER_ID" ]]; then
        break
    fi
    sleep 1
done

echo ""
"${STATUS_CMD[@]}" | head -n 12 || true
echo ""

ONION_HOST=""
if [[ "$ENABLE_ONION" -eq 1 ]]; then
    echo "==> Configuring Tor v3 HiddenService for LUCID relay on 127.0.0.1:${RELAY_PORT}..."
    install -d -m 0755 /etc/tor/torrc.d
    if [[ -f /etc/tor/torrc ]] && ! grep -Eq '^[[:space:]]*%include[[:space:]]+/etc/tor/torrc\.d/\*\.conf' /etc/tor/torrc; then
        printf '\n%%include /etc/tor/torrc.d/*.conf\n' >> /etc/tor/torrc
    fi
    cat > /etc/tor/torrc.d/lucidd-relay.conf <<EOF
# Managed by setup-cloud-relay.sh (--enable-onion)
HiddenServiceDir /var/lib/tor/lucidd-relay/
HiddenServiceVersion 3
HiddenServicePort ${RELAY_PORT} 127.0.0.1:${RELAY_PORT}
EOF
    chmod 0644 /etc/tor/torrc.d/lucidd-relay.conf
    systemctl enable --now tor >/dev/null 2>&1 || true
    systemctl reload-or-restart tor
    for _ in $(seq 1 15); do
        if [[ -s /var/lib/tor/lucidd-relay/hostname ]]; then
            ONION_HOST="$(tr -d '[:space:]' < /var/lib/tor/lucidd-relay/hostname)"
            break
        fi
        sleep 1
    done
    if [[ -z "$ONION_HOST" ]]; then
        echo "WARNING: Tor did not generate /var/lib/tor/lucidd-relay/hostname within 15s. Check 'journalctl -u tor'." >&2
    fi
fi

if [[ -n "$PEER_ID" ]]; then
    MULTIADDR="/ip4/${PUBLIC_IP}/tcp/${RELAY_PORT}/p2p/${PEER_ID}"
    echo "================================================================"
    echo "Cloud Relay is UP!"
    echo ""
    echo "Relay multiaddr:"
    echo "  ${MULTIADDR}"
    if [[ -n "$ONION_HOST" ]]; then
        ONION_ID="${ONION_HOST%.onion}"
        ONION_MULTIADDR="/onion3/${ONION_ID}:${RELAY_PORT}/p2p/${PEER_ID}"
        echo ""
        echo "Tor v3 onion multiaddr (exit-node-free, use with --tor-socks5 127.0.0.1:9050):"
        echo "  ${ONION_MULTIADDR}"
    fi
    echo ""
    echo "Add this single DNS TXT record for zero-config auto-discovery (IPv4 literal required):"
    echo "  Host:  bootstrap.phasebased.net"
    echo "  Type:  TXT"
    echo "  Value: ${MULTIADDR}"
    echo ""
    echo "IMPORTANT: Back up ${IDENTITY_FILE} offline (0600). Infrastructure mode refuses"
    echo "to mint a replacement key on restart so DNS pins never break silently."
    echo "================================================================"
else
    echo "Cloud Relay started, but PeerId was not spotted in logs yet. Inspect with:"
    echo "  ${JOURNAL_CMD[*]}"
fi

if [[ "$ENABLE_WEB_GATEWAY" -eq 1 ]]; then
    install_web_gateway
fi
