# Running Community Infrastructure: Relays and Mirrored Web Gateways

Phase has no central server. There is no account database, no session store, no global load balancer and no master copy of anything. Anyone can strengthen the network by running one or both of two independent roles:

| Role | What it does | You need | What you can observe |
|---|---|---|---|
| **Community Relay** (`lucidd --mode infrastructure`) | Libp2p Circuit Relay v2, AutoNAT and rendezvous, so peers behind home routers and carrier NAT can reach each other. | Linux, a static public IPv4, inbound TCP 4001 (or 443) | Peer IP addresses and the volume of Noise-encrypted traffic. Never prompt text. |
| **Mirrored Public Web Gateway** (`lucidd --mode consume-only --ephemeral-identity --web-gateway-listen …`) | A zero-login browser chat page served from your own domain and backed by volunteer providers in the opt-in Public Pool. | Linux, a domain name, Caddy (or another TLS proxy), inbound 80 and 443 | Visitor IPs at your proxy, and prompts in plaintext in memory, because TLS ends on your machine. |

Both roles run unprivileged under systemd and can share one small VPS. All examples below use documentation placeholders: the IP `203.0.113.10` and the domain `chat.example.org`. Substitute your own values. Never publish private addresses, SSH aliases or tokens in issues or pull requests.

---

## Why there is no central database or single load balancer

Every routing decision happens at the edge, from local evidence:

1. **Discovery runs over a Kademlia DHT.** Providers publish what they serve, and Public Pool donors publish into a separate signed public catalog and rendezvous namespace (`phase-lucid-public-v1`). Any node can look providers up directly. Relays forward encrypted streams and host rendezvous registrations. They keep no user, chat or session records, and losing one relay loses no state.
2. **Each consumer balances load within a model itself.** For each model, every consuming node, whether a Desktop app, a CLI daemon or a gateway, ranks candidate providers with its own pure, total-order `CandidateRankKey`. The keys, in order: integrity tier, refusal backoff, reputation band, live in-flight load, connection path, RTT band, observed throughput and TTFT, then a deterministic tiebreak (`crates/lucidd/src/router/mod.rs:448`). Two gateways can rank the same providers differently, and that is by design.
3. **Each gateway balances `Auto` across models on its own.** A browser sending `"model": "auto"` asks that gateway to choose a live public model. The gateway scores candidates by model capability, minus its own in-flight streams per model, minus decaying backpressure from recent queued or busy replies. The terminal SSE frame names the model that actually answered. This state lives in that gateway's memory only, and mirrors share nothing.
4. **Public prompts are never sprayed across strangers.** A public chat goes to exactly one provider and is never silently re-sent to a second stranger, by the router or by `Auto` ([RECEIPT-SPEC.md §9](RECEIPT-SPEC.md#9-routing-rules-that-keep-verification-meaningful)).

The result: every relay and mirror adds capacity and its own separate failure domain. If one fails, only the streams it was carrying are lost. There is nothing to register, replicate or synchronize. To run a mirror, you put a gateway behind your own URL.

---

## Before you start

- A Linux host (`x86_64` or `aarch64`) with systemd and root access. The services themselves never run as root.
- **Relay:** a static public IPv4 address. RFC 1918, loopback and carrier-grade NAT/Tailscale (`100.64.0.0/10`) addresses are rejected. Inbound TCP 4001 (or 443) must be open.
- **Gateway:** a DNS name with A/AAAA records pointing at the host, [Caddy v2](https://caddyserver.com/docs/install), and inbound 80 and 443 for Caddy.
- Read every script before running it as root.

Loopback ports in use (never expose these):

| Listener | Purpose |
|---|---|
| `127.0.0.1:11434` | Relay's local `lucidd` HTTP API |
| `127.0.0.1:11436` | Gateway node's own `lucidd` HTTP API (kept separate so the two services never collide) |
| `127.0.0.1:8788` | Web gateway, reachable only through Caddy |

---

## Part 1: Community Relay

```bash
curl -fsSLo setup-cloud-relay.sh \
  https://raw.githubusercontent.com/msitarzewski/phase/main/scripts/setup-cloud-relay.sh
less setup-cloud-relay.sh                      # read it first
sudo bash setup-cloud-relay.sh --ip 203.0.113.10
```

What the script does in root mode:

- Creates the locked-down `lucid` system user (`/usr/sbin/nologin`, no sudo) and installs `lucidd` into `/home/lucid/.local/bin`. The release archive is verified against `SHA256SUMS.txt` fail-closed.
- Writes `/etc/systemd/system/lucidd-relay.service`: `User=lucid`, `NoNewPrivileges`, `ProtectSystem=strict`, `ProtectHome=read-only`, `MemoryDenyWriteExecute`, plus memory, CPU and task caps.
- Opens **only** the relay port in `ufw`, and only if `ufw` is active. SSH, Caddy and other rules are left untouched.
- Prints your relay multiaddr: `/ip4/203.0.113.10/tcp/4001/p2p/<relay-peer-id>`.

| Option | Effect |
|---|---|
| `--port 443` | Listen on 443 instead of 4001. Systemd grants only `CAP_NET_BIND_SERVICE`. |
| `--tag vX.Y.Z` / `--prerelease` | Pin a release, or allow release candidates. |
| `--no-firewall` | Leave `ufw` alone. |
| `--enable-onion` | Also publish the relay as a Tor v3 onion service (needs the `tor` package). |
| `--enable-web-gateway` | Also install the web gateway from [Part 2](#part-2-mirrored-public-web-gateway). |
| `--reinit-identity` | **Deliberately** mint a new relay identity. See below. |

**Share your relay.** Give people the multiaddr. They can use it with `lucidd --relay-peer <multiaddr>`, or `--no-default-bootstrap --relay-peer <multiaddr>` for strict out-of-band pinning. The script also prints a TXT record for `bootstrap.phasebased.net`. That zone belongs to the project, so to be listed there, open an issue with your multiaddr.

**Upgrade the relay.** Re-run the script with your relay flags but without `--enable-web-gateway`. It reinstalls the verified release and restarts the relay. It never touches the identity key or the gateway binary. Adding `--enable-web-gateway` upgrades the gateway as well.

### The identity-key rule: back it up, never overwrite it

The relay's `PeerId` comes from `/home/lucid/.config/phase/identity.key` (mode `0600`, owner `lucid`). Every user who pinned your multiaddr depends on that key staying the same. If it changes, every pin breaks.

- Infrastructure mode refuses to start without an existing key. It never generates a replacement silently.
- `lucidd init-identity` is load-or-create: it verifies an existing key and never overwrites it.
- The setup script refuses to reprovision if relay config exists but the key is missing. Restore the key from backup instead of passing `--reinit-identity`, unless you really intend to rotate.
- The web gateway never uses this key. It runs with `--ephemeral-identity`, and its unit makes `/home/lucid/.config` inaccessible to it.
- Never copy another node's key over this one, and never reuse this key on a Desktop, a gateway or a second relay.

Back up the key offline:

```bash
sudo install -m 0600 /home/lucid/.config/phase/identity.key ./relay-identity.key.backup
# Copy relay-identity.key.backup to encrypted offline storage, then remove the local copy:
shred -u ./relay-identity.key.backup
```

Restore it, or move the relay to a new server. **On a fresh host, restore the key *before* the first setup run**, or setup will mint a new identity:

```bash
sudo useradd --system --create-home --home-dir /home/lucid --shell /usr/sbin/nologin lucid  # fresh host only
sudo install -d -m 0700 -o lucid -g lucid /home/lucid/.config /home/lucid/.config/phase
sudo install -m 0600 -o lucid -g lucid relay-identity.key.backup /home/lucid/.config/phase/identity.key
sudo bash setup-cloud-relay.sh --ip 203.0.113.10        # reuses the restored key
sudo -u lucid env HOME=/home/lucid /home/lucid/.local/bin/lucidd init-identity   # prints "Identity verified" and the PeerId
```

---

## Part 2: Mirrored Public Web Gateway

The gateway serves the same zero-login, multilingual chat page as the project's own gateways. It accepts text-only chats, sends them to opt-in Public Pool providers, and streams the replies back over Server-Sent Events. Most of its guarantees are compiled in and fail closed:

- It refuses to start unless it runs with `--mode consume-only --ephemeral-identity`. The Ed25519 identity lives in memory only, and its sidecar files go to a mode-`0700` temporary directory.
- No prompt logging. The page has a SHA-256 hash-locked Content-Security-Policy and no third-party scripts.
- Limits:
  - Per client IP (IPv6 keyed per `/64`): 2 concurrent streams, and a burst of 6 chats refilling at 1 every 10 s.
  - Global: 64 concurrent streams and 256 connections, with at most 8 connections per IP.
  - Request: 10 s header and body timeouts, a 64 KiB body, 20 messages, 16,384 characters, 2,048 reply tokens and a 120 s total.
- Optional web grounding is hardened against SSRF. Bring-your-own Brave or Tavily search keys (`X-Lucid-Search-Key`) are used only for the search call itself. They are never stored, logged or forwarded to AI peers.

### Option A: one flag (relay + gateway on the same host)

```bash
sudo bash setup-cloud-relay.sh --ip 203.0.113.10 --enable-web-gateway
```

In addition to the relay, this:

1. Copies the verified `lucidd` to `/home/lucid/.local/bin/lucidd-webgw`. Because the gateway runs its own copy, relay upgrades never change it, and you can upgrade it on its own schedule.
2. Writes `/var/lib/lucidd-webgw/.config/lucidd/node.toml` with `public_consume_enabled = true`, the opt-in without which a consume-only node will not use the Public Pool. An existing file is kept.
3. Installs and starts `lucidd-web-gateway.service` on `127.0.0.1:8788` (unit shown below), then waits for `/api/gateway/health`.
4. Prints the Caddy snippet below. **It does not configure Caddy or open 80 and 443 for you.**

Without `--enable-web-gateway`, the script behaves exactly as before.

### Option B: by hand (gateway only, any Linux host)

```bash
# 1. Unprivileged user + verified binary (CLI only; the installer adds no services by default)
sudo useradd --system --create-home --home-dir /home/lucid --shell /usr/sbin/nologin lucid
curl -fsSLo /tmp/install-lucid.sh https://raw.githubusercontent.com/msitarzewski/phase/main/scripts/install-lucid.sh
(cd /tmp && sudo -u lucid env HOME=/home/lucid bash /tmp/install-lucid.sh --prefix /home/lucid/.local)
sudo install -m 0755 -o lucid -g lucid /home/lucid/.local/bin/lucidd /home/lucid/.local/bin/lucidd-webgw

# 2. Opt the gateway node into consuming the Public Pool (it never provides or shares anything)
sudo install -d -m 0700 -o lucid -g lucid /var/lib/lucidd-webgw /var/lib/lucidd-webgw/.config /var/lib/lucidd-webgw/.config/lucidd
printf 'schema = 1\npublic_consume_enabled = true\n' | sudo tee /var/lib/lucidd-webgw/.config/lucidd/node.toml >/dev/null
sudo chown lucid:lucid /var/lib/lucidd-webgw/.config/lucidd/node.toml
sudo chmod 0600 /var/lib/lucidd-webgw/.config/lucidd/node.toml

# 3. Install the unit below as /etc/systemd/system/lucidd-web-gateway.service, then:
sudo systemctl daemon-reload
sudo systemctl enable --now lucidd-web-gateway.service
curl -s http://127.0.0.1:8788/api/gateway/health
```

### Hardened systemd unit

This is the exact unit `--enable-web-gateway` writes. It passes `systemd-analyze verify` on systemd 255, and `systemd-analyze security` rates its exposure 3.8 ("OK").

```ini
[Unit]
Description=lucidd — stateless Public Pool web chat gateway (consume-only, ephemeral identity)
Documentation=https://github.com/msitarzewski/phase/blob/main/docs/community-infrastructure.md
After=network-online.target
Wants=network-online.target
StartLimitIntervalSec=600
StartLimitBurst=20

[Service]
Type=simple
User=lucid
Group=lucid
UMask=0077
# Private HOME: node.toml + seeded policy.toml only. No identity, no prompts.
StateDirectory=lucidd-webgw
StateDirectoryMode=0700
Environment=HOME=/var/lib/lucidd-webgw
Environment=LUCIDD_HOST=127.0.0.1
Environment=LUCIDD_PORT=11436
Environment=RUST_LOG=warn
ExecStart=/home/lucid/.local/bin/lucidd-webgw --mode consume-only --ephemeral-identity --web-gateway-listen 127.0.0.1:8788 --web-gateway-trusted-proxy 127.0.0.1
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
InaccessiblePaths=-/home/lucid/.config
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
```

> [!IMPORTANT]
> The flag is `--web-gateway-trusted-proxy` (with `-trusted-`). It tells the gateway to take the client IP from the rightmost `X-Forwarded-For` value, but only on connections that come from `127.0.0.1`, which is Caddy. Without it, every visitor would appear as `127.0.0.1` and all of them would share one rate-limit bucket. With it, a chat sent straight to `127.0.0.1:8788` without `X-Forwarded-For` is rejected with `400 Invalid client address`. Test through Caddy.

### Caddyfile (TLS, unbuffered SSE, headers)

```caddyfile
chat.example.org {
	# No 'encode' directive: compression would buffer SSE token streams.
	# No 'log' directive: Caddy keeps no access log unless you add one.
	header {
		Strict-Transport-Security "max-age=31536000"
		-Server
	}
	reverse_proxy 127.0.0.1:8788 {
		flush_interval -1
	}
}
```

This passes `caddy validate` and is already in `caddy fmt` form (Caddy v2.11). Why each piece is there:

- **TLS:** Caddy gets and renews certificates automatically for `chat.example.org`.
- **`flush_interval -1`:** each SSE frame (status, token, terminal receipt) is flushed to the browser immediately.
- **No `encode gzip`/`zstd`:** compression buffers SSE frames, and `zstd` has broken Safari streaming before. The HTML page is a single small file, so there is little to gain anyway.
- **Headers:** add HSTS and drop the `Server` banner. **Do not override the gateway's own security headers.** It already sends a hash-locked `Content-Security-Policy`, `X-Frame-Options: DENY`, `X-Content-Type-Options: nosniff`, `Referrer-Policy: no-referrer` and `Cache-Control: no-store`. Replacing the CSP would either break the page or weaken it.
- **`X-Forwarded-For`:** Caddy (2.5+) discards any client-supplied value and sends the real client IP, which is what the gateway expects. If you put a CDN in front of Caddy, set Caddy's `trusted_proxies` to that CDN's published ranges. Never trust arbitrary sources.
- **`Host`:** Caddy passes the visitor's `Host` header on. The gateway uses it to refuse chats sent from other sites, and to put your own address in its link previews and search tags. Don't rewrite it.
- **No access log:** Caddy writes none unless you add a `log` directive. Keep it that way, and never log request bodies or headers. The `X-Lucid-Search-Key` header carries visitors' own search API keys.

Then run `sudo systemctl reload caddy` and check:

```bash
curl -sS https://chat.example.org/api/gateway/health
curl -sSI https://chat.example.org/ | grep -iE 'content-security-policy|strict-transport-security'
python3 scripts/bench-gateway.py --url https://chat.example.org --requests 6
```

`scripts/bench-gateway.py` uses only the Python standard library. It reports:

- completion rate
- the `receipt_verified` / `canary_qualified` / `unverified` breakdown
- which models `Auto` chose
- p50/p95/p99 for queue wait, time to first token, generation time and total latency

Run `--dry-run` for an offline self-test. Every benchmark chat uses real volunteer GPU time, so keep runs small, and benchmark only gateways you operate.

### Operating the gateway

- **Upgrade the gateway alone:**
  ```bash
  sudo install -m 0755 -o lucid -g lucid /path/to/verified/lucidd /home/lucid/.local/bin/lucidd-webgw.new
  sudo mv -f /home/lucid/.local/bin/lucidd-webgw.new /home/lucid/.local/bin/lucidd-webgw
  sudo systemctl restart lucidd-web-gateway
  ```
  Alternatively, re-run `setup-cloud-relay.sh --enable-web-gateway`, which upgrades both services. Verify any binary against the release `SHA256SUMS.txt` first.
- **Logs:** `journalctl -u lucidd-web-gateway`. The unit sets `RUST_LOG=warn`. The gateway writes no per-request logs.
- **Health:** `GET /api/gateway/health` reports provider count and pooled GPU memory. It reports aggregate speed only once at least 3 providers are online.
- **Restarts are safe.** A restart drops in-flight streams and the in-memory rate-limit and `Auto` state, and the gateway comes back with a fresh ephemeral identity.

---

## Privacy and zero-PII checklist

What a gateway **keeps**: nothing about visitors on disk. In memory it holds bounded per-IP token buckets (at most 4,096 tracked, evicted when idle) and per-model in-flight counters. There are no cookies, accounts or analytics, and no prompt logs. Chat history stays in the visitor's browser, and only if they opt in.

What **volunteer providers** see: the prompt text, which they need in order to run the model, plus your gateway node's short-lived `PeerId` and your server's IP address. They never see the visitor's IP.

What **you, the operator,** could see: TLS ends on your machine, so visitor IPs and plaintext prompts pass through your memory. Visitors are trusting you to run unmodified software. You can earn that trust:

- Run released, checksum-verified builds, and say which version you run (`lucidd --version`).
- `lucidd` is **AGPL-3.0-or-later**. If you modify it and serve it to users over a network, you must offer those users the corresponding source.
- Never add access logs, header logging, request-body capture, analytics or third-party scripts. Never reuse the gateway on a persistent identity.
- Remember that the verification badge comes from *your* node's receipt checks ([RECEIPT-SPEC.md §8.2](RECEIPT-SPEC.md#82-web-gateway-sse-verification-in-the-terminal-frame)). Visitors who need to verify for themselves should run their own node.

What **relay operators** see: connection metadata (IP addresses, timing, volume) for peers that use the relay, and Noise-encrypted bytes. They never see prompt plaintext.

See also: [RECEIPT-SPEC.md](RECEIPT-SPEC.md) (what verification proves and does not prove), [SECURITY.md](../SECURITY.md), [Cloud Relay & Tor help](../site/help/cloud-relay-and-privacy.md) and [CLI flags](../site/help/cli-and-env.md).
