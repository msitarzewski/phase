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

## LUMEN managed sd-cli distribution

The engine embeds the same manifest (`crates/lucidd/src/runtime_manager.rs`).
Desktop requests installation through its native confirmation dialog and the
authenticated image configuration endpoint; it does not download, choose an
executable, or accept a caller-supplied URL, path, filename, or digest.
The engine requires an explicit `{"action":"install_managed_runtime","confirm_permission":true}`.
In Tor/TailsOS mode the image API and installer remain disabled before
filesystem access or HTTPS client creation.

The release is [stable-diffusion.cpp master-1195-f036d77](https://github.com/leejet/stable-diffusion.cpp/releases/tag/master-1195-f036d77).
The following archive digests match the upstream release asset listing;
the executable and companion-file digests were independently measured from
the downloaded, verified ZIPs. The complete per-member inventory is in
`managed-runtimes.json#sd_cli` (JSON object).

| Target / upstream build | ZIP SHA-256 | sd-cli SHA-256 |
|---|---|---|
| macOS 26.7.2 ARM64 Metal | `58cecd47f311c3f9f631481103088360df01aa0d11dc3aaea9b57f8861efc79a` | `50f8c00289ca35a957462f733441abde6276c58769661c907961aaeb8cd00b3c` |
| Linux Ubuntu 26.04 x64 CPU | `2c8dc4f5484a65fd569d32bc498701abb46653d03d7c0093bcb6d7c1edb5d375` | `f56bf6faa9e79c3fe3deb70b1fc7b7ec3f384c414ac633c04beb8bd7d26e2e0a` |
| Windows x64 CPU | `8b6446e99c00d800a109c2d47ef3ffb2b9ac8c9478a219ddef4e67770bc00c23` | `46da856312163aee25e3a42b14c3766677ae01960d1e603d99f03c9c65a8bce8` |

These are byte-integrity pins, not a new cross-platform execution
qualification. **Windows provisioning and managed execution are disabled**
until owner-private ACL checks are implemented and verified. Its archive
and member pins remain available for offline integrity qualification only.
Other targets and CUDA/ROCm/Vulkan variants have no managed
pin. Linux compatibility outside the named Ubuntu build environment has not
been established. The unmodified upstream build is for local generation:
distributed placement and helper executables require separately provisioned
and qualified developer components. Auto selects local generation for a
managed runtime even when Cluster mode is on; an explicit distributed
request is refused. Image sharing remains off by default.

### Installation and rollback

1. Select **Install managed runtime** from the image settings and approve
   the native dialog. The node must be in a non-Tor mode with its image
   engine available.
2. The engine selects only its compile-time target pin. It permits HTTPS
   port 443 on the exact GitHub release and release-asset hosts, checks
   every redirect, disables environment proxy discovery, and bounds the
   download by both the pinned length and 128 MiB.
3. It verifies the archive SHA-256 before parsing the ZIP. Only pinned,
   flat regular files are extracted, with individual exact length and
   digest checks, at most 128 members and a 256 MiB total extracted cap.
   The server executable and launch scripts are not installed.
4. A private staged generation is verified before publishing a new
   `lumen-config.json` runtime pointer atomically. On Unix, the generation,
   its runtime root and the state directory are synchronized before and
   after pointer publication, in addition to the atomic writer's file and
   parent synchronization. Failure before publication drops the staged generation and leaves the previous
   configuration/distribution in place. Previous verified generations
   are retained for rollback with their matching signed application and
   private configuration, not as a way to bypass the current pins. Remove
   obsolete generations only with the engine stopped and after checking
   the configured path.
5. Each managed generation is checked against the current compiled binary
   and companion-file pins together at the execution boundary, after model
   hashing and private scratch preparation and immediately before spawning
   sd-cli. Missing, changed, linked, or unexpected files fail closed.
   **Verify or repair managed runtime** repeats verification and downloads
   again only if required.

The integrity boundary assumes the local state directory, its ancestors,
and operating-system loader are trusted, and only the owning account can
modify managed files. The final digest check narrows the check-to-spawn
window but does not provide a sandbox or protect against a hostile process
with the same account's filesystem access, administrator privileges, or a
compromised operating system. Do not use this qualification on such hosts.

### Updating and qualifying LUMEN pins

Node.js maintenance automation does not update LUMEN pins. It preserves
the `sd_cli` object during Node.js LTS updates. LUMEN asset changes require
independent review of the upstream release, measured archive and extracted
file digests, native compatibility, licensing, and a new signed release.
Run the offline manifest verifier, workspace tests, Clippy, and Desktop
tests. To additionally exercise the real ZIP extraction path, obtain the
three archives from the pinned release and place them in a private
qualification directory using their original filenames:

```sh
LUMEN_QUALIFICATION_ARCHIVES=/path/to/verified-archives \
  cargo test -p lucidd sd_cli_extracts_all_real_release_archives -- --ignored
```

The test checks the archive and every installed member without executing
the runtime or handling model weights. It does not qualify a signed
installer, a full native model generation on Windows/Linux, or recovery
from a forced termination of the entire host/daemon. The unpatched
upstream sd-cli does not implement the development helper's stdin
lifeline; graceful cancel, subprocess failure, deadline, client disconnect,
and helper revocation are separate from abrupt daemon termination.
If helper termination or reaping cannot be confirmed, the engine logs a
sanitized error and retains the GPU/workload lease until reaping succeeds. Clean
machine installer, process-crash recovery, and platform execution tests
remain public-release gates. The development helper's encrypted Phase
transport admits enrolled peers only and bridges a loopback-only native
RPC socket inside the private engine lifecycle. The native socket itself
is not OS-user-authenticated; shared, untrusted multi-user hosts and a
packaged distributed helper are not qualified by these pins.
