# 261130_tor-socks5-onion-tails

## Objective
Implement fail-closed native Tor SOCKS5 transport (`--tor-socks5`), native v3 `.onion` (`/onion3/<56-char>:<port>`) routing, TailsOS Join-Only desktop mode, opt-in `--enable-onion` relay setup, and updated Tor/TailsOS documentation.

## Outcome
- ✅ `phase-net`: 67/67 passed (including real `/onion3` Noise+Yamux over RFC 1928 + RFC 1929 `IsolateSOCKSAuth` mock SOCKS5 proxy + Phase RPC round-trip + fail-closed checks)
- ✅ `lucidd`: 531 lib passed / 0 failed, 27 bin passed / 0 failed
- ✅ `lucid-desktop`: 31/31 Rust tests passed, `svelte-check` 0 errors / 0 warnings, `vite build` clean
- ✅ `cargo fmt --check` + `cargo clippy --all-targets -- -D warnings` (workspace + desktop) clean
- ✅ `bash -n scripts/setup-cloud-relay.sh` clean
- ✅ Review: Approved

## Files Modified
- `crates/phase-net/src/discovery/tor_socks5.rs` — New zero-`unsafe`, zero-external-crate fail-closed `Socks5TorTransport` (RFC 1928 + RFC 1929 `IsolateSOCKSAuth`, `/onion3` Base32 `ATYP = 0x03`, private/LAN/QUIC rejection)
- `crates/phase-net/src/discovery/mod.rs`, `crates/phase-net/src/lib.rs`, `crates/phase-net/src/discovery/tests.rs` — Swarm-level fail-closed transport substitution (zero direct TCP/QUIC registered when `tor_socks5` is set), peer-address ingestion & dial filtering, `/onion3` observability/Kademlia support, and end-to-end mock-SOCKS5 libp2p test
- `crates/lucidd/src/main.rs`, `crates/lucidd/src/ollama/mod.rs`, `crates/lucidd/src/ollama/tests.rs`, `crates/lucidd/tests/http_api.rs`, `crates/lucidd/tests/llama_worker.rs` — `--tor-socks5` / `LUCID_TOR_SOCKS5` fail-closed CLI validation, Join-Only enforcement, clearnet DNS/updater/runtime-download kill-switches, and `tor_socks5_active`/`tor_socks5_proxy` in `GET /api/lucid/status`
- `apps/lucid-desktop/src-tauri/src/lib.rs`, `apps/lucid-desktop/src/lib/api.ts`, `apps/lucid-desktop/src/lib/PopoverWindow.svelte`, `apps/lucid-desktop/src/lib/OnboardingSheet.svelte`, `apps/lucid-desktop/src/App.svelte` — `LUCID_TOR_SOCKS5` sidecar wiring, updater kill-switch, purple `Tor SOCKS5 · Protected` indicator, and Private Join-Only onboarding
- `scripts/setup-cloud-relay.sh` — Opt-in `--enable-onion` Tor v3 HiddenService drop-in
- `docs/tails-and-tor-guide.md` — End-to-end native `--tor-socks5`, `/onion3` relay, TailsOS desktop/CLI, and `.onion` `Onion-Location` static site guide

## Security & Architecture Notes
- Direct TCP and QUIC transports are physically absent from the `libp2p::Swarm` when `tor_socks5` is configured, preventing any clearnet fallback or UDP leak.
- Private IPv4/IPv6, loopback, link-local, CGNAT, `.local`/`.localhost`, and QUIC/UDP addresses are rejected at both peer-address ingestion and `dial()` (closing the TailsOS LAN firewall exemption).
- Zero new crates added; `#![deny(unsafe_code)]` preserved across `phase-net` and `lucid-desktop`.
