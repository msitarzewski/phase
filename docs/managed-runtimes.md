# Managed Runtimes Maintenance Runbook

LUCID Desktop can optionally download a private, portable **Node.js LTS** runtime into `<state_dir>/runtime/node/current` for users who enable `npx`-based MCP servers (such as Chrome DevTools MCP) on machines without a system Node.js installation.

Because LUCID owns that runtime's download and update path, it is maintained as a formal part of the Phase security and release stack.

## Source of Truth

- **Pinned Manifest**: `apps/lucid-desktop/src-tauri/managed-runtimes.json`
  - Embedded at compile time via `include_str!("../managed-runtimes.json")` in `apps/lucid-desktop/src-tauri/src/tools_hub.rs`.
  - Contains exact official SHA-256 hashes for all 6 desktop targets: `win-x64`, `win-arm64`, `darwin-arm64`, `darwin-x64`, `linux-x64`, `linux-arm64`.
- **Audit / Update Script**: `scripts/check-managed-runtimes.py`
- **Automated Schedule**: `.github/workflows/runtime-maintenance.yml` (Mondays 14:00 UTC + manual `workflow_dispatch`)

## Security Boundaries

1. **No Trust-on-First-Use of Remote Index JSON**: LUCID Desktop never queries mutable `index.json` at runtime. Every download URL and SHA-256 digest is pinned in git and compiled into the signed LUCID binary.
2. **Strict Host & Size Limits**: Downloads allow only `https://nodejs.org` (and `*.nodejs.org` redirects, max 4 hops) with a 128 MiB streaming cap.
3. **Fail-Closed Verification**: SHA-256 is computed over the streamed bytes and must match the compiled pin before extraction.
4. **Atomic Swap + Rollback**: Active MCP sessions are gracefully shut down (releasing Windows `.exe` locks), the previous runtime is moved aside, the verified runtime is swapped into `current/`, and `installed.json` is written atomically. If activation fails, the previous runtime is restored.
5. **Tor / TailsOS Isolation**: Managed runtime downloads and external MCP subprocesses remain disabled when Tor mode is active.

## Maintenance Policy & SLAs

| Event | SLA | Action |
|---|---|---|
| Node.js LTS **security release** (`"security": true` in `index.json`) | **48 hours** | Run `--update`, pass QA, cut a LUCID desktop release so users see the in-app **Update Runtime** banner. |
| Routine Node.js LTS minor/patch release | **Monthly** (or bundled with next LUCID release) | Run `--update`, pass QA, include in next release. |
| Tracked LTS major within **90 days of EOL** | **>= 60 days before EOL** | Upgrade `track`, `codename`, `eol`, and hashes to the next Active LTS line (`v26.x` Lithium, etc.) and verify `chrome-devtools-mcp` across macOS/Windows/Linux. |

## How to Bump the Pinned Runtime

1. Check upstream status:
   ```bash
   python3 scripts/check-managed-runtimes.py --check-upstream
   ```
2. Update `managed-runtimes.json` with verified official `SHASUMS256.txt` hashes:
   ```bash
   python3 scripts/check-managed-runtimes.py --update
   ```
3. Verify offline schema, Rust tests, and clippy:
   ```bash
   python3 scripts/check-managed-runtimes.py --verify-local
   cargo test --manifest-path apps/lucid-desktop/src-tauri/Cargo.toml
   cargo clippy --manifest-path apps/lucid-desktop/src-tauri/Cargo.toml --all-targets -- -D warnings
   ```
4. Commit the updated `managed-runtimes.json` and release LUCID Desktop. Existing users with a managed runtime installed will automatically see an **Update to vX.Y.Z** callout inside **Tools Hub**.
