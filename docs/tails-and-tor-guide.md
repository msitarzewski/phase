# TailsOS and Tor: fail-closed native `--tor-socks5` and v3 `.onion` relays

This guide covers running LUCID as a **Join-Only consumer** over Tor on **TailsOS**, **Linux**, or **macOS**, and optionally exposing a dedicated LUCID Cloud Relay and static website as **v3 `.onion` hidden services**.

## Fail-closed transport guarantees

When `--tor-socks5 <HOST:PORT>` (or `LUCID_TOR_SOCKS5=<HOST:PORT>`) is set, LUCID enforces a **hard, fail-closed Tor transport boundary** inside `phase-net`, `lucidd`, and `lucid-desktop`:

- **Zero clearnet socket fallback:** Direct TCP and QUIC/UDP transports are **not registered on the libp2p swarm at all**. Every peer connection physically traverses the configured loopback SOCKS5 proxy (`127.0.0.1:9050` for system Tor / TailsOS, `127.0.0.1:9150` for Tor Browser) or fails closed.
- **Native v3 `.onion` support (`/onion3/<56-char>:<port>`):** `/onion3/...` and `/dns*` multiaddrs are forwarded verbatim via SOCKS5 `ATYP = 0x03` (domain name), preventing local DNS leaks and eliminating Tor exit nodes when dialing an onion relay.
- **Per-destination circuit isolation (`IsolateSOCKSAuth`):** Each `(identity, target)` sends distinct RFC 1929 SOCKS5 credentials so Tor assigns isolated circuits instead of multiplexing unrelated peers onto one circuit.
- **Zero LAN / RFC 1918 bypass:** Private IPv4/IPv6, loopback, link-local, CGNAT, multicast, `.local`/`.localhost`, and QUIC/UDP peer addresses are rejected both at peer-address ingestion (Identify / Rendezvous / Kademlia) and inside `dial()`. This closes the TailsOS LAN firewall exemption.
- **Join-Only & clearnet kill-switch:** mDNS, AutoNAT, DCUtR, direct listeners, clearnet DNS TXT bootstrap (`bootstrap.phasebased.net`), local worker/cluster/content serving, runtime binary downloads (`/api/lucid/runtime/setup`), `lucidd update`, and desktop GitHub update checks are all disabled.

## What this protects (and what it does not)

When Tor carries the consumer's outbound connection, neither the relay nor reachable serving devices see the consumer's ordinary IP address or network location. On TailsOS, an ordinary reboot discards all unpersisted state.

This is **not prompt confidentiality from the serving GPU**. The serving peer must receive and process the prompt, and the operator of that GPU can observe process memory, inputs, outputs, or logs. Tor also does not hide content from the selected serving device or protect a user who includes identifying information in a prompt. Use an explicitly enrolled, trusted serving circle for sensitive work.

## Consumer workflow (CLI)

Connect to a Tor v3 `.onion` relay (exit-node-free, recommended) or a literal public IPv4 TCP relay over Tor:

```bash
lucidd \
  --tor-socks5 127.0.0.1:9050 \
  --bootstrap-peer /onion3/<56-CHAR-ONION-ID>:4001/p2p/<RELAY_PEER_ID> \
  --relay-peer /onion3/<56-CHAR-ONION-ID>:4001/p2p/<RELAY_PEER_ID>
```

Or using a public IPv4 TCP relay (goes through a Tor exit node):

```bash
lucidd \
  --tor-socks5 127.0.0.1:9050 \
  --bootstrap-peer /ip4/<RELAY_IP>/tcp/443/p2p/<RELAY_PEER_ID> \
  --relay-peer /ip4/<RELAY_IP>/tcp/443/p2p/<RELAY_PEER_ID>
```

Notes:
- `--tor-socks5` accepts **only** a loopback proxy address (`127.0.0.1` or `[::1]`).
- `--tor-socks5` automatically forces `--mode consume-only`, `--outbound-only`, and `--no-default-bootstrap`.
- Passing `--mode worker`, `--mode infrastructure`, `--worker`, `--listen-address`, `--external-address`, `--bootstrap-dns`, `--dns-fallback`, `--serve-model-content`, or any LAN/loopback/QUIC multiaddr causes `lucidd` to exit immediately before opening any socket.

## Consumer workflow (LUCID Desktop on TailsOS / Linux / macOS)

Launch the desktop app in fail-closed Tor Join-Only mode via environment variables:

```bash
LUCID_TOR_SOCKS5=127.0.0.1:9050 \
LUCID_RELAY_PEERS='["/onion3/<56-CHAR-ONION-ID>:4001/p2p/<RELAY_PEER_ID>"]' \
lucid-desktop
```

In this mode:
- The menubar popover, main window header, and onboarding sheet display a purple **`Tor SOCKS5 · Protected`** indicator.
- Onboarding opens directly in **Private Join-Only Mode** (zero local GPU/disk hosting prompts, even on high-memory machines).
- Automatic GitHub update checks and one-click runtime downloads are hard-disabled in both the Rust backend and UI.
- Built-in desktop chat keeps conversation history strictly in RAM (never written to `localStorage` or disk).

## Running an exit-node-free v3 `.onion` Cloud Relay

Operators of a dedicated Linux relay host can expose both the standard public TCP relay and an exit-node-free Tor v3 `.onion` endpoint in one command:

```bash
sudo apt update && sudo apt install -y tor
sudo ./scripts/setup-cloud-relay.sh \
  --ip 203.0.113.10 \
  --enable-onion
```

This example uses an RFC 5737 documentation IPv4 address; replace it with the host's static public IPv4. The script installs a drop-in `/etc/tor/torrc.d/lucidd-relay.conf` forwarding port `4001` (or `443` with `--port 443`) to `127.0.0.1:<PORT>` and prints the ready-to-share `/onion3/<56-CHAR-ONION-ID>:<PORT>/p2p/<RELAY_PEER_ID>` multiaddr.

Root is used only during setup. `lucidd` runs unprivileged under `User=lucid` with systemd sandboxing (`NoNewPrivileges`, `ProtectSystem=strict`, `MemoryDenyWriteExecute`).

## First-class `.onion` website (`phasebased.net` + `Onion-Location`)

The static site in [`site/`](../site/) contains zero third-party fonts, trackers, or external scripts, so it serves cleanly over Tor Browser at Safest security level without CDN intermediaries:

1. Expose the local static web server as a Tor v3 hidden service (`/etc/tor/torrc.d/phasebased-site.conf`):

   ```text
   HiddenServiceDir /var/lib/tor/phasebased-site/
   HiddenServiceVersion 3
   HiddenServicePort 80 127.0.0.1:8080
   ```

2. Add the standard `Onion-Location` header on the clearnet HTTPS virtual host (e.g., in Caddy) so Tor Browser displays the purple **`.onion available`** button automatically:

   ```caddyfile
   header Onion-Location "http://<56-CHAR-SITE-ONION-ID>.onion{uri}"
   ```

## Authorization and identity tradeoffs

- **Default-deny routing:** Connecting to a relay does **not** authorize arbitrary peers. Requests route only to explicitly enrolled or pinned circle devices. Verify every relay and serving PeerID out of band.
- **Ephemeral identity (default on TailsOS):** Keep `lucidd`'s state on the amnesic volume for minimal cross-boot linkability. Each boot generates a fresh PeerID that must re-enroll with your trusted circle.
- **Repeatable identity (Tails Dotfiles):** Persisting `identity.key` and enrollment grants keeps your PeerID stable across boots, at the cost of durable cross-boot linkability on the removable volume. Never store prompt transcripts or invitation secrets in persistent storage.

## Verification checklist

1. Confirm `GET /api/lucid/status` reports `"tor_socks5_active": true` and `"tor_socks5_proxy": "127.0.0.1:9050"`.
2. Verify Tor is listening on the configured loopback port (`ss -tlnp | grep 9050` or `127.0.0.1:9150` for Tor Browser).
3. Confirm both `--bootstrap-peer` and `--relay-peer` use the operator-verified `/onion3/.../p2p/<PEER_ID>` (or public TCP `/ip4/.../tcp/<PORT>/p2p/<PEER_ID>`).
4. Remember that relay reachability, circle enrollment, and serving-GPU authorization are three independent checks.
