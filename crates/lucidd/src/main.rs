// SPDX-License-Identifier: AGPL-3.0-or-later

//! `lucidd` daemon binary — boots the Ollama-compatible HTTP surface on
//! :11434 (or `LUCIDD_PORT`) backed by the LUCID M5 router.
//!
//! Wiring:
//!
//! 1. Persistent `NodeIdentity` (libp2p PeerId + receipt signing).
//! 2. `phase_net::Discovery` for the DHT and the bounded batch/live job-relay
//!    protocols.
//! 3. `PhaseNetDhtTransport` + `ModelRegistry` for the model index.
//! 4. `PolicyEngine` for operator-controlled gating.
//! 5. Optional local `Worker` (development Echo, llama.cpp, or Apple-Silicon
//!    MLX). With `--no-local-worker` the daemon is consume-only: every request
//!    goes to a peer or refuses.
//! 6. `Router` glues 1–5 and exposes a per-request decision API the
//!    Ollama HTTP layer wraps.

use std::collections::HashSet;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use clap::{Parser, Subcommand, ValueEnum};
use lucidd::content::{ContentPlane, ContentPlaneConfig, LocalGgufActivation};
use lucidd::echo::EchoWorker;
use lucidd::ollama::{
    AppState, ModelActivationOp, ModelActivator, ResidentModel, ResidentModelsProvider,
    TelemetryTracker,
};
use lucidd::registry::DhtTransport;
use lucidd::reputation::{
    EvidenceRuntime, OperatorOverride, DEFAULT_EVIDENCE_RETENTION, MAX_OPERATOR_OVERRIDES,
};
use lucidd::router::queue::{SlotQueue, SlotQueueConfig};
use lucidd::router::{
    make_inbound_relay_handlers_with_public_config, RedundantVerificationConfig,
    Router as LucidRouter,
};
use lucidd::{
    LlamaCppConfig, LlamaCppWorker, MlxConfig, MlxWorker, ModelRegistry, PhaseNetDhtTransport,
    PolicyEngine,
};
use phase_artifact_server::ArtifactStore;
use phase_identity::{default_identity_path, NodeIdentity};
use phase_net::discovery::PUBLIC_POOL_NAMESPACE;
use phase_net::{
    is_allowed_tor_multiaddr, Discovery, DiscoveryConfig, Multiaddr, PeerId, ReachabilityConfig,
    ReachabilityRole, RelayServerLimits, RendezvousServerLimits, TorSocks5Config,
};
use phase_protocol::DynWorker;

#[derive(Debug, Clone, Copy, ValueEnum, PartialEq, Eq)]
enum WorkerChoice {
    /// In-tree EchoWorker. No GPU required; reverses your message.
    Echo,
    /// LlamaCppWorker, shells out to `llama-server`.
    LlamaCpp,
    /// Apple-Silicon MLX worker, shells out to a pinned `mlx_lm.server` entry point.
    Mlx,
}

#[derive(Debug, Clone, Copy, ValueEnum, PartialEq, Eq)]
enum NodeMode {
    /// Auto-select from `~/.config/lucidd/node.toml`: consume-only until the
    /// user explicitly approves providing models and a pinned runtime.
    Auto,
    /// Run a local worker. Same node can also serve peers via the inbound
    /// job-relay handler if --no-local-worker is not set.
    Worker,
    /// Consume-only peer: no local worker is loaded; requests route to a
    /// serving peer or are refused. `relay` remains a CLI compatibility alias.
    #[value(name = "consume-only", alias = "relay")]
    ConsumeOnly,
    /// Public infrastructure node: no local inference worker; enables bounded
    /// circuit-relay and AutoNAT-server roles. Rendezvous serving is disabled
    /// until its registration store has hard quotas.
    Infrastructure,
}

mod agent_launcher;

#[derive(Debug, Subcommand)]
enum Command {
    /// Start Pi against a ready LUCID model.
    Pi(agent_launcher::LaunchArgs),
    /// Start OpenCode against a ready LUCID model.
    Opencode(agent_launcher::LaunchArgs),
    /// Explain Claude Code's gateway requirements.
    Claude(agent_launcher::LaunchArgs),
    /// Inspect this machine's hardware, existing inference tools (Ollama / LM
    /// Studio), and local GGUF models strictly read-only without changing state.
    Probe,
    /// List models available on your network and on this machine from the
    /// running local LUCID daemon.
    Models {
        /// Local LUCID daemon URL (must be loopback).
        #[arg(long, default_value = "http://127.0.0.1:11435")]
        api: String,
    },
    /// List live connected peers from the running local LUCID daemon.
    Peers {
        /// Local LUCID daemon URL (must be loopback).
        #[arg(long, default_value = "http://127.0.0.1:11435")]
        api: String,
    },
    /// Create a one-time invitation through the running local LUCID daemon.
    Invite {
        /// Local LUCID daemon URL (must be loopback).
        #[arg(long, default_value = "http://127.0.0.1:11435")]
        api: String,
        /// Invitation link lifetime in seconds (1..=3600).
        #[arg(long, default_value_t = 1800, conflicts_with = "code")]
        ttl_seconds: u64,
        /// Create a five-minute spoken code and wait for the other device.
        #[arg(long)]
        code: bool,
        /// Offer to exchange access in both directions.
        #[arg(long)]
        mutual: bool,
    },
    /// Join a private LUCID network using a link or spoken code.
    Join {
        /// Invitation link or spoken code, for example 742-coral-pine.
        invitation: String,
        /// Decline a reciprocal grant when joining with a spoken code.
        #[arg(long)]
        one_way: bool,
        /// Local LUCID daemon URL (must be loopback).
        #[arg(long, default_value = "http://127.0.0.1:11435")]
        api: String,
    },
    /// Run the whole-model independent-job baseline benchmark against a running
    /// loopback LUCID daemon (measures p50/p95 TTFT, throughput, peer
    /// distribution, and receipt verification; records no prompt payloads).
    Bench {
        /// Model name or CID to benchmark.
        #[arg(long)]
        model: String,
        /// Total requests to dispatch (1..=10000).
        #[arg(long, default_value_t = 12)]
        requests: usize,
        /// Maximum concurrent in-flight requests (1..=64).
        #[arg(long, default_value_t = 2)]
        concurrency: usize,
        /// Max tokens per request (1..=4096).
        #[arg(long, default_value_t = 64)]
        max_tokens: u32,
        /// Local LUCID daemon URL (must be loopback).
        #[arg(long, default_value = "http://127.0.0.1:11435")]
        api: String,
        /// Optional path to write sanitized JSON report.
        #[arg(long)]
        output: Option<PathBuf>,
    },
    /// Generate or verify the persistent node identity file (without starting
    /// the daemon) and print its PeerId. Used during one-time relay provisioning
    /// so `--mode infrastructure` never silently mints a new identity on restart.
    InitIdentity,
    /// Manage and preview Tier-1 Trusted-Circle pipeline sharding (`ShardWorker`).
    Cluster {
        #[command(subcommand)]
        action: ClusterCommand,
    },
    /// Check for or install a SHA-256-verified LUCID release update (macOS, Linux, Windows).
    Update {
        /// Check for a newer release without downloading or replacing the binary.
        #[arg(long)]
        check: bool,
        /// Install a specific release tag (e.g. `v0.2.0-rc12`) instead of the latest published tag.
        #[arg(long)]
        tag: Option<String>,
        /// GitHub release repository in `OWNER/REPO` form.
        #[arg(long, default_value = lucidd::updater::DEFAULT_RELEASE_REPO)]
        repo: String,
        /// Explicitly confirm replacing the installed `lucidd` executable after SHA-256 verification.
        #[arg(long)]
        yes: bool,
        /// Opt in to prerelease / release-candidate builds when resolving the latest tag.
        #[arg(long, default_value_t = false)]
        prerelease: bool,
        /// Emit machine-readable JSON output.
        #[arg(long)]
        json: bool,
    },
}

#[derive(Debug, Subcommand)]
enum ClusterCommand {
    /// Show this machine's Trusted-Circle cluster opt-in status and memory capacity.
    Status {
        /// Local LUCID daemon URL (must be loopback).
        #[arg(long, default_value = "http://127.0.0.1:11435")]
        api: String,
    },
    /// Inspect a local GGUF file header read-only to read architecture & exact layer count.
    Inspect {
        /// Path to a local `.gguf` file.
        path: PathBuf,
    },
    /// Preview a coordinator-signed Tier-1 Trusted-Circle layer split across peers.
    Plan {
        /// Model name (e.g., `llama3.3:70b-q4_k_m`).
        #[arg(long)]
        model: String,
        /// Optional path to a local `.gguf` file to read exact layer count & size.
        #[arg(long)]
        gguf: Option<PathBuf>,
        /// Transformer layer count when `--gguf` is omitted.
        #[arg(long, default_value_t = 80)]
        layers: u32,
        /// Approximate weight size in GiB when `--gguf` is omitted.
        #[arg(long, default_value_t = 42)]
        size_gib: u64,
        /// Peer capacities in `name:gib:backend` format (at least 2 peers),
        /// e.g. `--peer desktop-5060ti:12:cuda --peer mac-m1max:24:metal --peer mac-m5max:64:metal`.
        #[arg(long = "peer", value_name = "NAME:GIB:BACKEND", required = true)]
        peers: Vec<String>,
    },
}

#[derive(Debug, Parser)]
#[command(
    name = "lucidd",
    version,
    about = "LUCID inference daemon — verified local/peer inference behind an Ollama-compatible API."
)]
struct Cli {
    #[command(subcommand)]
    command: Option<Command>,

    /// Run mode (`auto` default reads node.toml safely; explicit `worker`,
    /// `consume-only`/`relay`, or `infrastructure` overrides it).
    #[arg(long, value_enum, default_value_t = NodeMode::Auto)]
    mode: NodeMode,

    /// Which `Worker` impl to expose on :11434. Required for worker mode;
    /// `echo` is an explicit development/test opt-in, never a production
    /// default. Ignored in consume-only/relay mode.
    #[arg(long, value_enum)]
    worker: Option<WorkerChoice>,

    /// Run without any local worker — every request gets routed to a
    /// peer over the Phase DHT or refused. Useful on GPU-less laptops
    /// that still want to be useful clients. Same effect as
    /// `--mode relay`.
    #[arg(long, default_value_t = false)]
    no_local_worker: bool,

    /// Directory containing `.gguf` model files. Required when
    /// `--worker llama-cpp`.
    #[arg(long)]
    model_dir: Option<PathBuf>,

    /// Content-addressed store for verified model weights. Defaults to
    /// `<model-dir>/.phase-artifacts` in llama-cpp mode and the platform's
    /// local-data directory in consume-only/content-provider mode.
    #[arg(long)]
    artifact_dir: Option<PathBuf>,

    /// Serve locally verified model blobs to authenticated Phase peers over
    /// the bounded content stream. Off by default: installing content does
    /// not implicitly opt an operator into contributing upload bandwidth.
    #[arg(long, default_value_t = false)]
    serve_model_content: bool,

    /// Absolute path to the trusted `llama-server` binary. Required with
    /// `--worker llama-cpp`; PATH lookup is intentionally not performed.
    #[arg(long)]
    llama_server_binary: Option<PathBuf>,

    /// `--n-gpu-layers` passed to llama-server. Use `-1` for "all" — the
    /// worker translates that to llama-server's `all` literal.
    #[arg(long, default_value_t = -1)]
    llama_n_gpu_layers: i32,

    /// Default `--ctx-size` for llama-server. Per-request `max_tokens`
    /// still applies on top of this.
    #[arg(long, default_value_t = 8192)]
    llama_ctx_size: usize,

    /// Store llama-server's KV cache as q8_0 (`--cache-type-k/-v q8_0`):
    /// about half the memory per token of context, at a small quality cost.
    #[arg(long, default_value_t = false)]
    llama_kv_cache_q8: bool,

    /// Optional loopback-only `ggml-rpc-server` endpoints (`127.0.0.1:<PORT>`)
    /// for Tier-1 Trusted-Circle sliced-layer execution across invited peers.
    #[arg(long, value_delimiter = ',')]
    llama_rpc_servers: Vec<String>,

    /// Optional comma-separated enrolled PeerIds for Tier-1 Trusted-Circle
    /// layer offload over the Noise-encrypted `/phase/shard-rpc/1.0.0` tunnel.
    /// Each peer gets an ephemeral `127.0.0.1` proxy that llama-server uses as
    /// one more `--rpc` endpoint (after any `--llama-rpc-servers`, in order).
    /// The peer admits the tunnel only if this node is enrolled there and its
    /// `cluster_enabled` is on; this node also requires `cluster_enabled`.
    #[arg(long, value_delimiter = ',', value_name = "PEER_ID")]
    llama_rpc_peers: Vec<String>,

    /// Optional comma-separated GPU layer split ratios (`--tensor-split`, e.g.
    /// `30,70`) used when `--llama-rpc-servers` or `--llama-rpc-peers` is set.
    /// llama.cpp orders a model's devices RPC-first: the weights apply to the
    /// `--rpc` endpoints in order, then to local GPUs.
    #[arg(long)]
    llama_tensor_split: Option<String>,

    /// Optional loopback port (`127.0.0.1:<PORT>`) of a local Tier-1
    /// Trusted-Circle stage runner. When set, inbound `/phase/shard-stage/1.0.0`
    /// requests are forwarded to this loopback bridge ONLY while `cluster_enabled`
    /// is opted in and caller authz + signed partition-plan verification pass.
    #[arg(long)]
    shard_stage_bridge_port: Option<u16>,

    /// Optional loopback port (`127.0.0.1:<PORT>`) of an operator-run
    /// `ggml-rpc-server -H 127.0.0.1 -p <PORT> -c`. When set, enrolled peers
    /// may open `/phase/shard-rpc/1.0.0` tunnels that are bridged to it, ONLY
    /// while `cluster_enabled` is on; turning it off drops live tunnels.
    /// When absent, lucidd instead runs the pinned `ggml-rpc-server` found
    /// beside the configured `llama-server` itself, on an ephemeral
    /// `127.0.0.1` port and only while `cluster_enabled` is on (default off),
    /// killing it when the opt-in is withdrawn or lucidd exits.
    #[arg(long)]
    shard_rpc_bridge_port: Option<u16>,

    /// Absolute path to the pinned `mlx_lm.server` entry point. Required with
    /// `--worker mlx`; PATH lookup is intentionally not performed.
    #[arg(long)]
    mlx_server_binary: Option<PathBuf>,

    /// Read-only local MLX model bundle. Required with `--worker mlx`; its
    /// bounded canonical bundle root becomes the advertised model CID.
    #[arg(long)]
    mlx_model_bundle: Option<PathBuf>,

    /// Canonical model alias to publish for the verified MLX bundle. Required
    /// with `--worker mlx` so a filesystem name never becomes network metadata.
    #[arg(long)]
    mlx_model_alias: Option<String>,

    /// Fixed loopback port for `mlx_lm.server`; zero asks Phase to reserve an
    /// ephemeral port immediately before spawn. The backend cannot inherit the
    /// listener, so the worker reports the residual close-to-bind race.
    #[arg(long, default_value_t = 0)]
    mlx_server_port: u16,

    /// Override the policy config path. Default:
    /// `~/.config/lucidd/policy.toml` (with the platform's XDG / AppSupport
    /// resolution). `lucidd` seeds a fully-commented default if absent.
    #[arg(long)]
    policy_config: Option<PathBuf>,

    /// Override the persistent node preferences path (`node.toml`).
    #[arg(long)]
    node_config: Option<PathBuf>,

    /// Private file containing the local native-control API bearer token.
    #[arg(long)]
    control_token_file: Option<PathBuf>,

    /// Private scoped bridge token file (or LUCID_BRIDGE_TOKEN_FILE).
    /// Defaults to bridge.token alongside the node identity.
    #[arg(long)]
    bridge_token_file: Option<PathBuf>,

    /// Append-only local execution-evidence store. By default this is placed
    /// beside the persistent identity as `reputation-evidence-v1.log`, which
    /// keeps evidence scoped to the observer PeerId that produced it.
    #[arg(long)]
    evidence_store: Option<PathBuf>,

    /// Locally block a serving PeerId from reputation-based routing. Repeatable
    /// and process-configured; no network record can override it.
    #[arg(long = "block-peer", value_name = "PEER_ID")]
    blocked_peers: Vec<String>,

    /// Authorize and prefer a serving PeerId. Repeatable; an explicit block wins.
    #[arg(long = "pin-peer", value_name = "PEER_ID")]
    pinned_peers: Vec<String>,

    /// Allow sending jobs to unenrolled, unpinned peers for open-network testing.
    #[arg(long)]
    allow_open_peers: bool,

    /// Durable signed-alias rollback/equivocation checkpoint. Defaults to a
    /// private sidecar of the persistent identity path.
    #[arg(long)]
    alias_replay_state: Option<PathBuf>,

    /// Deterministic remote jobs to spot-check redundantly, in permille.
    /// Zero disables redundant execution. Values above 1000 are rejected;
    /// the router additionally permits only one two-peer check at a time.
    #[arg(long, default_value_t = 0)]
    redundant_verification_permille: u16,

    /// Path to the persistent libp2p identity file. Default:
    /// `~/.config/phase/identity.key` (platform-aware). If absent, lucidd
    /// generates a fresh Ed25519 keypair on first run and persists it
    /// here, so subsequent restarts keep the same peer ID. Two lucidd
    /// instances on the same host need different paths.
    #[arg(long)]
    identity_path: Option<PathBuf>,

    /// libp2p TCP/QUIC listen port. Default `0` = ephemeral random.
    /// Set this to a known value (e.g. `4001`) when you want others to
    /// dial you across WAN with a stable multiaddr — port forwarding on
    /// the home router becomes possible, DNS-based bootstrap records can
    /// be written, etc.
    #[arg(long, default_value_t = 0)]
    libp2p_port: u16,

    /// Explicit direct listen multiaddrs, e.g. /ip4/127.0.0.1/tcp/4001.
    /// Defaults to IPv4/IPv6 wildcard TCP listeners when not outbound-only.
    #[arg(long = "listen-address", value_name = "MULTIADDR")]
    listen_addresses: Vec<String>,

    /// Connect through outbound transports and reserved relay circuits only.
    /// Disables direct peer listeners, multicast discovery and hole punching.
    #[arg(long, default_value_t = false)]
    outbound_only: bool,

    /// Route all libp2p peer traffic strictly through a local Tor SOCKS5 proxy
    /// (e.g. `127.0.0.1:9050` or `127.0.0.1:9150`). Fail-closed Join-Only mode:
    /// removes direct TCP/QUIC transports, disables mDNS/AutoNAT/DCUtR, skips
    /// clearnet DNS bootstrap, refuses local worker/cluster serving, and blocks
    /// clearnet runtime downloads and self-updates.
    #[arg(long = "tor-socks5", value_name = "HOST:PORT")]
    tor_socks5: Option<String>,

    /// Optional listen address for the stateless public-pool browser chat
    /// gateway (Wave 3, e.g. `127.0.0.1:8080`). Serves a zero-login web chat
    /// UI backed strictly by public-pool providers with per-IP rate limiting
    /// and zero prompt logging. Requires `--mode consume-only --ephemeral-identity`.
    #[arg(long = "web-gateway-listen", value_name = "HOST:PORT")]
    web_gateway_listen: Option<SocketAddr>,

    /// Optional immediate reverse-proxy IP trusted for rightmost
    /// `X-Forwarded-For` extraction on `--web-gateway-listen`. Off by default.
    #[arg(long = "web-gateway-trusted-proxy", value_name = "IP")]
    web_gateway_trusted_proxy: Option<std::net::IpAddr>,

    /// Use a fresh in-memory Ed25519 identity (never written to disk) for
    /// stateless consume-only / public-pool web gateway deployments.
    #[arg(long, default_value_t = false)]
    ephemeral_identity: bool,

    /// Multiaddrs of bootstrap peers to dial on startup. Repeatable.
    /// Format: `/ip4/x.x.x.x/tcp/<port>/p2p/<peer-id>` or
    /// `/dns4/host/tcp/<port>/p2p/<peer-id>`. Without bootstraps, a node
    /// on its own LAN finds peers via mDNS; WAN peers won't find each
    /// other without at least one configured bootstrap.
    #[arg(long = "bootstrap-peer", value_name = "MULTIADDR")]
    bootstrap_peers: Vec<String>,

    /// Public Phase relay/rendezvous multiaddrs. Repeatable. Ordinary nodes
    /// reserve a circuit through each bounded candidate and use the pinned
    /// PeerId for rendezvous. By default bootstrap peers are also tried as
    /// relay candidates; use `--no-bootstrap-relays` to opt out.
    #[arg(long = "relay-peer", value_name = "MULTIADDR")]
    relay_peers: Vec<String>,

    /// Do not treat configured/DNS bootstrap peers as relay candidates.
    /// Explicit `--relay-peer` values remain active.
    #[arg(long, default_value_t = false)]
    no_bootstrap_relays: bool,

    /// DNS domains to query for TXT-record bootstrap peers. Each TXT
    /// record at the queried name is interpreted as one multiaddr in the
    /// same format as `--bootstrap-peer`. Repeatable.
    ///
    /// Example: `--bootstrap-dns bootstrap.phasebased.net` queries:
    ///   `dig TXT bootstrap.phasebased.net`
    /// and dials every multiaddr it gets back. The foundation maintains
    /// `bootstrap.phasebased.net` with one TXT per public relay so a
    /// fresh install can join the network with zero out-of-band setup.
    #[arg(long = "bootstrap-dns", value_name = "DOMAIN")]
    bootstrap_dns: Vec<String>,

    /// Disable the foundation bootstrap domain for offline/LAN-only use.
    /// Explicit `--bootstrap-dns` and `--bootstrap-peer` values still apply.
    #[arg(long = "no-default-bootstrap", default_value_t = false)]
    no_default_bootstrap: bool,

    /// Opt in to falling back to public DNS resolvers (Cloudflare 1.1.1.1
    /// / Google 8.8.8.8) when the system resolver config can't be loaded.
    /// SEC-09: this widens the set of resolvers you trust for bootstrap
    /// records, so it is OFF by default — without it, a node that can't
    /// read its resolver config fails the DNS-bootstrap step closed and
    /// logs loudly rather than silently trusting a public resolver.
    #[arg(long = "dns-fallback", default_value_t = false)]
    dns_fallback: bool,

    /// Operator-confirmed externally reachable libp2p multiaddr. Repeatable.
    /// Infrastructure nodes need at least one public address before relay
    /// reservations can be granted safely.
    #[arg(long = "external-address", value_name = "MULTIADDR")]
    external_addresses: Vec<String>,

    /// Disable circuit-relay service while retaining other infrastructure
    /// roles. Valid only with `--mode infrastructure`.
    #[arg(long, default_value_t = false)]
    no_relay_server: bool,

    /// Disable AutoNAT service while retaining relay/rendezvous roles. Valid
    /// only with `--mode infrastructure`.
    #[arg(long, default_value_t = false)]
    no_autonat_server: bool,

    /// Allow `--mode infrastructure` to create a brand-new identity file if
    /// missing. Off by default in infrastructure mode so a missing key file on
    /// a pinned cloud relay fails closed instead of silently rotating PeerId.
    #[arg(long, default_value_t = false)]
    init_identity: bool,

    /// Explicitly opt in to registering this node's relay address in the
    /// public worker rendezvous namespace (`phase-lucid-workers`). Default OFF
    /// so Trusted Circle nodes never silently self-list in public directories.
    #[arg(long, default_value_t = false)]
    register_public_rendezvous: bool,

    /// Exit gracefully when stdin reaches EOF (used by parent launchers such as
    /// LUCID Desktop so force-quitting the GUI never orphans `lucidd` or leaves
    /// the identity lock held).
    #[arg(long, default_value_t = false)]
    exit_on_stdin_eof: bool,

    /// Optional absolute path to a private (`0600`) operator-managed `plasm`
    /// JSON config file opting into LOCAL-ONLY approved-module numerical WASM
    /// compute over the authenticated loopback control API. Default disabled.
    /// Must be paired with `--wasm-artifacts`; disabled in Tor and
    /// infrastructure modes.
    #[arg(long, value_name = "PATH")]
    wasm_config: Option<PathBuf>,

    /// Optional absolute path to a private (`0700`) pre-populated local
    /// `ArtifactStore` directory for approved PLASM modules. Must be paired
    /// with `--wasm-config`. No modules are ever fetched or uploaded.
    #[arg(long, value_name = "DIR")]
    wasm_artifacts: Option<PathBuf>,
}

/// SEC-09: per-domain cap on accepted bootstrap multiaddrs. A spoofed or
/// MITM'd TXT record set returning thousands of multiaddrs would otherwise
/// be dialed unbounded (connection-flood / fd-exhaustion). 64 is well
/// above the realistic relay count for the foundation record.
const MAX_BOOTSTRAP_ADDRS_PER_DOMAIN: usize = 64;
const DEFAULT_BOOTSTRAP_DOMAIN: &str = "bootstrap.phasebased.net";
const MAX_RELAY_CLIENT_CANDIDATES: usize = 8;
const LUCID_RENDEZVOUS_NAMESPACE: &str = "phase-lucid-workers";
/// Concurrent executions for the echo worker, which has no GPU backend to
/// double-book; GPU workers use the queue's single-slot default.
const ECHO_MAX_ACTIVE_SLOTS: usize = 4;
const RENDEZVOUS_TTL_SECONDS: u64 = 2 * 60 * 60;
const RENDEZVOUS_DISCOVER_LIMIT: u64 = 64;
const PUBLIC_DISCOVERY_REFRESH_INTERVAL: std::time::Duration = std::time::Duration::from_secs(60);
const PUBLIC_CATALOG_REFRESH_INTERVAL: std::time::Duration = std::time::Duration::from_secs(30);
const RENDEZVOUS_REFRESH_INTERVAL: std::time::Duration = std::time::Duration::from_secs(5 * 60);
const REACHABILITY_RETRY_INTERVAL: std::time::Duration = std::time::Duration::from_secs(30);
const RELAY_RECONCILE_INTERVAL: std::time::Duration = std::time::Duration::from_secs(15);
const RELAY_RESERVE_MIN_BACKOFF: std::time::Duration = std::time::Duration::from_secs(15);
const RELAY_RESERVE_MAX_BACKOFF: std::time::Duration = std::time::Duration::from_secs(120);
const REACHABILITY_OPERATION_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(15);
const DNS_BOOTSTRAP_REFRESH_INTERVAL: std::time::Duration = std::time::Duration::from_secs(10 * 60);
const DNS_BOOTSTRAP_EMPTY_RETRY_INTERVAL: std::time::Duration = std::time::Duration::from_secs(30);

#[derive(Debug, Clone)]
struct PreparedMlxStartup {
    config: MlxConfig,
    alias: String,
    metadata: lucidd::MlxBundleMetadata,
}

/// Resolve and fully validate the local-only MLX startup contract before any
/// persistent identity, DNS, libp2p listener, or HTTP listener is opened.
/// Construction is repeated with the persistent identity later so a mutation
/// between preflight and advertisement is still rejected.
fn prepare_mlx_startup(cli: &Cli, platform_supported: bool) -> Result<PreparedMlxStartup, String> {
    if !platform_supported {
        return Err("MLX backend requires macOS on Apple Silicon".into());
    }
    let runtime = cli.mlx_server_binary.as_ref().cloned().ok_or_else(|| {
        "--mlx-server-binary is required with --worker mlx and must be an absolute trusted path"
            .to_string()
    })?;
    if !runtime.is_absolute() {
        return Err("--mlx-server-binary must be an absolute trusted path".into());
    }
    let bundle = cli
        .mlx_model_bundle
        .as_ref()
        .cloned()
        .ok_or_else(|| "--mlx-model-bundle is required with --worker mlx".to_string())?;
    let alias = cli
        .mlx_model_alias
        .as_deref()
        .ok_or_else(|| "--mlx-model-alias is required with --worker mlx".to_string())?;
    let normalized_alias =
        lucidd::normalize_model_alias(alias).map_err(|error| error.to_string())?;
    if normalized_alias != alias {
        return Err("--mlx-model-alias must already be in canonical normalized form".into());
    }

    let metadata = lucidd::inspect_mlx_bundle(&bundle).map_err(|error| error.to_string())?;
    if metadata.context_length.is_none() {
        return Err(
            "verified MLX bundle config.json does not declare an unambiguous supported context length"
                .into(),
        );
    }
    let config = MlxConfig::new(runtime, bundle, metadata.model_cid, cli.mlx_server_port);
    let probe = MlxWorker::new(NodeIdentity::generate(), config.clone())
        .map_err(|error| error.to_string())?;
    if probe.bundle_metadata() != metadata {
        return Err("MLX bundle metadata changed during startup preflight".into());
    }

    Ok(PreparedMlxStartup {
        config,
        alias: normalized_alias,
        metadata,
    })
}

/// Fail fast on an inconsistent Tier-1 RPC offload flag set: non-loopback or
/// malformed `--llama-rpc-servers`, malformed or duplicate `--llama-rpc-peers`,
/// a malformed `--llama-tensor-split`, a `--llama-tensor-split` with no RPC
/// endpoint at all (which llama-server would otherwise silently ignore), too
/// many endpoints, or a zero `--shard-rpc-bridge-port`.
fn validate_llama_rpc_cli(cli: &Cli) -> Result<Vec<PeerId>, String> {
    if cli.shard_rpc_bridge_port == Some(0) {
        return Err("--shard-rpc-bridge-port must be a non-zero loopback port".into());
    }
    lucidd::worker_llama::rpc_peers::validate_rpc_offload_cli(
        &cli.llama_rpc_servers,
        &cli.llama_rpc_peers,
        cli.llama_tensor_split.as_deref(),
    )
    .map_err(|error| error.to_string())
}

/// Resolve the effective Tier-1 RPC peer list and tensor split.
/// Explicit CLI offload flags always win; otherwise, when the local worker is
/// `llama-cpp` and `node.toml` has `cluster_enabled = true` plus saved
/// `cluster_rpc_peers`, those persisted settings activate automatically.
fn resolve_effective_rpc_offload(
    cli: &Cli,
    node_cfg: &lucidd::node_config::NodeConfig,
    worker_choice: Option<WorkerChoice>,
) -> Result<(Vec<PeerId>, Option<String>), String> {
    let cli_peers = validate_llama_rpc_cli(cli)?;
    let has_cli_offload = !cli.llama_rpc_servers.is_empty()
        || !cli.llama_rpc_peers.is_empty()
        || cli.llama_tensor_split.is_some();
    if has_cli_offload {
        return Ok((cli_peers, cli.llama_tensor_split.clone()));
    }
    if worker_choice == Some(WorkerChoice::LlamaCpp)
        && node_cfg.cluster_enabled
        && !node_cfg.cluster_rpc_peers.is_empty()
    {
        let peers = lucidd::worker_llama::rpc_peers::validate_rpc_offload_cli(
            &[],
            &node_cfg.cluster_rpc_peers,
            node_cfg.cluster_tensor_split.as_deref(),
        )
        .map_err(|error| format!("invalid persisted cluster_rpc_peers in node.toml: {error}"))?;
        return Ok((peers, node_cfg.cluster_tensor_split.clone()));
    }
    Ok((Vec::new(), None))
}

/// This node's measured backend and safe working set, read from the cached
/// hardware probe; `None` until the probe has run. Feeds both the helper's
/// capacity offers and the coordinator's own slice capacity.
fn probed_capacity(
    probe: Arc<tokio::sync::RwLock<Option<lucidd::runtime_manager::SystemProbe>>>,
) -> Arc<dyn Fn() -> Option<lucidd::cluster::offer::HelperCapacity> + Send + Sync> {
    Arc::new(move || {
        let probe = probe.try_read().ok()?;
        let hardware = &probe.as_ref()?.hardware;
        Some(lucidd::cluster::offer::HelperCapacity {
            backend: hardware.gpu_backend.clone(),
            safe_working_set_bytes: hardware.recommended_max_model_bytes,
            max_budget_bytes: hardware.physical_pool_bytes(),
            devices: u8::try_from(hardware.gpu_count).unwrap_or(u8::MAX),
        })
    })
}

fn probed_device_metadata(
    probe: Arc<tokio::sync::RwLock<Option<lucidd::runtime_manager::SystemProbe>>>,
) -> Arc<dyn Fn() -> (Option<String>, Option<String>) + Send + Sync> {
    Arc::new(move || {
        let Ok(guard) = probe.try_read() else {
            return (None, None);
        };
        let Some(probe_ref) = guard.as_ref() else {
            return (None, None);
        };
        let hw = &probe_ref.hardware;
        let device_name = lucidd::node_config::sanitize_device_name(&hw.device_name);
        let mem_bytes = if hw.gpu_backend != "metal" && hw.gpu_backend != "cpu" {
            hw.gpu_vram_bytes.unwrap_or(hw.total_memory_bytes)
        } else {
            hw.total_memory_bytes
        };
        let mem_gb = (mem_bytes as f64 / (1024_f64 * 1024_f64 * 1024_f64)).round() as u64;
        let chip = hw
            .gpu_name
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .unwrap_or_else(|| match hw.gpu_backend.as_str() {
                "metal" => "Apple Silicon".to_string(),
                "cuda" => "NVIDIA GPU".to_string(),
                "vulkan" => "Vulkan GPU".to_string(),
                "rocm" => "AMD GPU".to_string(),
                _ => format!("{}-core CPU", hw.cpu_cores),
            });
        let raw_summary = if mem_gb > 0 {
            format!("{chip} · {mem_gb} GB")
        } else {
            chip
        };
        let hardware_summary = lucidd::node_config::sanitize_hardware_summary(&raw_summary);
        (device_name, hardware_summary)
    })
}

/// SEC-09: validate one TXT-derived bootstrap string. Returns `Some` only
/// for a multiaddr that (a) starts with `/` (multiaddr shape) and (b)
/// pins a `/p2p/<peer-id>` component. The PeerID pin is what makes a
/// spoofed record at worst "dial this host" rather than "trust this
/// identity" — libp2p Noise rejects the handshake if the host can't prove
/// the pinned PeerID.
fn validate_bootstrap_multiaddr(raw: &str) -> Option<String> {
    let s = raw.trim();
    let parsed: Multiaddr = s.parse().ok()?;
    let components = parsed
        .iter()
        .map(|component| component.to_string())
        .collect::<Vec<_>>();
    let peer_components = components
        .iter()
        .filter(|component| component.starts_with("/p2p/"))
        .collect::<Vec<_>>();
    if peer_components.len() != 1 || components.last() != peer_components.first().copied() {
        return None;
    }
    Some(parsed.to_string())
}

/// SEC-09: filter candidate TXT strings down to valid, PeerID-pinned
/// multiaddrs, capping at `cap`. Pure + testable; the async resolver feeds
/// it the decoded TXT chunks. Returns `(accepted, truncated)`.
fn collect_valid_bootstrap_addrs<'a, I>(candidates: I, cap: usize) -> (Vec<String>, bool)
where
    I: IntoIterator<Item = &'a str>,
{
    let mut out = Vec::new();
    let mut truncated = false;
    for cand in candidates {
        if let Some(valid) = validate_bootstrap_multiaddr(cand) {
            if out.len() >= cap {
                truncated = true;
                break;
            }
            out.push(valid);
        }
    }
    (out, truncated)
}

/// Validate a relay candidate as a concrete transport multiaddr ending in a
/// pinned PeerId, then derive the circuit-listen address. Appending only after
/// an exact terminal `/p2p/<peer>` prevents an attacker-controlled suffix from
/// changing which relay receives the reservation.
fn relay_reservation_target(raw: &str) -> Result<(PeerId, String), String> {
    let candidate = raw.trim().trim_end_matches('/');
    if candidate.is_empty() || candidate.contains("/p2p-circuit") {
        return Err("relay candidate must be a direct, peer-pinned multiaddr".to_string());
    }
    let segments = candidate.split('/').collect::<Vec<_>>();
    if segments.len() < 3 || segments[segments.len() - 2] != "p2p" {
        return Err("relay candidate must end in /p2p/<peer-id>".to_string());
    }
    let peer_id = segments
        .last()
        .ok_or_else(|| "relay candidate is missing its peer id".to_string())?
        .parse::<PeerId>()
        .map_err(|_| "relay candidate contains an invalid peer id".to_string())?;
    // `Discovery::listen` performs the authoritative Multiaddr parse before
    // the value reaches libp2p. Validate the base here too so malformed
    // operator input fails before a background task is started.
    candidate
        .parse::<Multiaddr>()
        .map_err(|_| "relay candidate is not a valid multiaddr".to_string())?;
    Ok((peer_id, format!("{candidate}/p2p-circuit")))
}

fn validate_web_gateway_cli(cli: &Cli, tor_socks5_active: bool) -> Result<(), &'static str> {
    if cli.web_gateway_trusted_proxy.is_some() && cli.web_gateway_listen.is_none() {
        return Err("--web-gateway-trusted-proxy requires --web-gateway-listen");
    }
    if cli.web_gateway_listen.is_some() && tor_socks5_active {
        return Err("--web-gateway-listen cannot be combined with --tor-socks5");
    }
    if cli.web_gateway_listen.is_some()
        && (cli.mode != NodeMode::ConsumeOnly || !cli.ephemeral_identity)
    {
        return Err(
            "--web-gateway-listen requires --mode consume-only --ephemeral-identity so anonymous browser chats never use a persistent Trusted Circle identity",
        );
    }
    Ok(())
}

/// Validate fail-closed `--tor-socks5` / `LUCID_TOR_SOCKS5` CLI invariants
/// before any identity, DNS, libp2p, or HTTP resource is initialized.
fn validate_tor_socks5_cli(
    cli: &Cli,
    env_tor_socks5: Option<&str>,
) -> Result<Option<TorSocks5Config>, String> {
    let raw = cli.tor_socks5.as_deref().or(env_tor_socks5);
    let Some(raw) = raw else {
        return Ok(None);
    };
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    let proxy_addr: SocketAddr = trimmed.parse().map_err(|err| {
        format!(
            "--tor-socks5 must be a loopback HOST:PORT socket address (e.g. 127.0.0.1:9050), got {trimmed:?}: {err}"
        )
    })?;
    let cfg = TorSocks5Config::new(proxy_addr);
    cfg.validate().map_err(|err| err.to_string())?;

    if matches!(cli.mode, NodeMode::Infrastructure | NodeMode::Worker) {
        return Err(
            "--tor-socks5 enforces Join-Only (consume-only) mode and cannot be combined with --mode worker or --mode infrastructure"
                .to_string(),
        );
    }
    if cli.worker.is_some() {
        return Err(
            "--tor-socks5 enforces Join-Only (consume-only) mode and cannot be combined with --worker"
                .to_string(),
        );
    }
    if cli.serve_model_content {
        return Err("--tor-socks5 cannot be combined with --serve-model-content".to_string());
    }
    if !cli.listen_addresses.is_empty() {
        return Err("--tor-socks5 cannot be combined with --listen-address".to_string());
    }
    if !cli.external_addresses.is_empty() {
        return Err("--tor-socks5 cannot be combined with --external-address".to_string());
    }
    if !cli.bootstrap_dns.is_empty() || cli.dns_fallback {
        return Err(
            "--tor-socks5 prohibits clearnet DNS bootstrap (--bootstrap-dns / --dns-fallback); pass explicit --bootstrap-peer or --relay-peer multiaddrs (e.g. /onion3/...)"
                .to_string(),
        );
    }
    if cli.shard_rpc_bridge_port.is_some() || cli.shard_stage_bridge_port.is_some() {
        return Err(
            "--tor-socks5 cannot serve inbound shard bridges (--shard-rpc-bridge-port / --shard-stage-bridge-port)"
                .to_string(),
        );
    }
    if cli.wasm_config.is_some() || cli.wasm_artifacts.is_some() {
        return Err(
            "--tor-socks5 disables local WASM compute (--wasm-config / --wasm-artifacts)"
                .to_string(),
        );
    }
    for (flag, list) in [
        ("--bootstrap-peer", &cli.bootstrap_peers),
        ("--relay-peer", &cli.relay_peers),
    ] {
        for raw_addr in list {
            let parsed: Multiaddr = raw_addr
                .parse()
                .map_err(|err| format!("invalid {flag} multiaddr {raw_addr:?}: {err}"))?;
            if !is_allowed_tor_multiaddr(&parsed, false) {
                return Err(format!(
                    "{flag} {raw_addr:?} is blocked in --tor-socks5 mode (private/LAN/loopback/QUIC addresses are forbidden)"
                ));
            }
        }
    }
    Ok(Some(cfg))
}

/// Validate explicit operator opt-in for local-only PLASM numerical compute.
/// Disabled by default; fails closed in Tor and infrastructure modes and when
/// only one of `--wasm-config` / `--wasm-artifacts` is supplied.
fn validate_local_wasm_cli(
    cli: &Cli,
    effective_mode: NodeMode,
    tor_socks5_active: bool,
) -> Result<Option<(&std::path::Path, &std::path::Path)>, String> {
    match (&cli.wasm_config, &cli.wasm_artifacts) {
        (None, None) => Ok(None),
        (Some(_), None) | (None, Some(_)) => Err(
            "--wasm-config and --wasm-artifacts must both be provided to enable local WASM compute"
                .to_string(),
        ),
        (Some(_), Some(_)) if tor_socks5_active => {
            Err("local WASM compute is disabled in --tor-socks5 mode".to_string())
        }
        (Some(_), Some(_)) if effective_mode == NodeMode::Infrastructure => {
            Err("local WASM compute cannot be combined with --mode infrastructure".to_string())
        }
        (Some(cfg), Some(artifacts)) => Ok(Some((cfg.as_path(), artifacts.as_path()))),
    }
}

/// Child environment that binaries of a `llama.cpp` runtime directory need
/// beyond the cleared default: a Linux CUDA build loads the CUDA 12 runtime
/// libraries from the host's install, found next to `libggml-cuda.so`.
fn llama_runtime_extra_env(runtime_binary: &std::path::Path) -> Vec<(String, String)> {
    #[cfg(target_os = "linux")]
    {
        let mut env = Vec::new();
        if let Some(bin_dir) = runtime_binary.parent() {
            if bin_dir.join("libggml-cuda.so").exists() {
                if let Some(cuda_dir) = lucidd::runtime_manager::find_linux_cuda12_lib_dir() {
                    if let Ok(canon_cuda) = cuda_dir.canonicalize() {
                        env.push((
                            "LD_LIBRARY_PATH".to_string(),
                            format!("{}:{}", bin_dir.display(), canon_cuda.display()),
                        ));
                    }
                }
            }
        }
        env
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = runtime_binary;
        Vec::new()
    }
}

/// Configuration of the zero-CLI Tier-1 provider, or why it cannot run on
/// this node (fail closed: nothing is ever spawned). It runs the pinned
/// `ggml-rpc-server` found beside the configured `llama-server`, which must
/// be owned by root or `trusted_owner`.
fn managed_shard_rpc_config(
    cli: &Cli,
    node_cfg: &lucidd::node_config::NodeConfig,
    trusted_owner: u32,
) -> Result<lucidd::shard_worker::ManagedRpcServerConfig, String> {
    let default_rt = lucidd::runtime_manager::default_runtime_dir().ok();
    managed_shard_rpc_config_with_runtime_dir(cli, node_cfg, trusted_owner, default_rt.as_deref())
}

fn managed_shard_rpc_config_with_runtime_dir(
    cli: &Cli,
    node_cfg: &lucidd::node_config::NodeConfig,
    trusted_owner: u32,
    runtime_dir: Option<&std::path::Path>,
) -> Result<lucidd::shard_worker::ManagedRpcServerConfig, String> {
    let discovered_pinned =
        if cli.llama_server_binary.is_none() && node_cfg.llama_server_binary.is_none() {
            runtime_dir.and_then(lucidd::runtime_manager::find_installed_pinned_llama_server_in)
        } else {
            None
        };
    let llama_server = cli
        .llama_server_binary
        .as_ref()
        .or(node_cfg.llama_server_binary.as_ref())
        .or(discovered_pinned.as_ref())
        .ok_or("no llama-server runtime is configured")?;
    let binary = lucidd::shard_worker::locate_pinned_ggml_rpc_server(llama_server, trusted_owner)
        .map_err(|error| format!("{error:#}"))?;
    let cache_dir = lucidd::shard_worker::default_managed_rpc_cache_dir()
        .map_err(|error| format!("{error:#}"))?;
    let mut config = lucidd::shard_worker::ManagedRpcServerConfig::new(binary, cache_dir);
    config.extra_env = llama_runtime_extra_env(config.binary.path());
    Ok(config)
}

/// The account that owns this node's identity key: the operator, trusted
/// (with root) to own the runtime binaries lucidd runs for peers.
fn node_owner_uid(identity_path: &std::path::Path) -> std::io::Result<u32> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        Ok(std::fs::metadata(identity_path)?.uid())
    }
    #[cfg(not(unix))]
    {
        let _ = identity_path;
        Ok(0)
    }
}

fn identity_sidecar_path(identity_path: &std::path::Path, suffix: &str) -> PathBuf {
    let mut name = identity_path
        .file_name()
        .map(|value| value.to_os_string())
        .unwrap_or_else(|| "identity".into());
    name.push(suffix);
    identity_path.with_file_name(name)
}

/// Guard holding the advisory exclusive OS lock beside `identity_path` and its
/// companion `.pid` file so another launcher can identify a running instance.
/// The kernel releases the lock automatically on normal exit or SIGKILL.
#[derive(Debug)]
struct IdentityInstanceLock {
    _file: std::fs::File,
    pid_path: std::path::PathBuf,
}

impl Drop for IdentityInstanceLock {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.pid_path);
    }
}

/// Acquire an advisory exclusive OS lock beside `identity_path` so two `lucidd`
/// daemons can never run simultaneously under the same PeerId / state files.
fn acquire_identity_instance_lock(
    identity_path: &std::path::Path,
) -> Result<IdentityInstanceLock, String> {
    let lock_path = identity_sidecar_path(identity_path, ".lock");
    let pid_path = identity_sidecar_path(identity_path, ".pid");
    if let Some(parent) = lock_path.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent)
                .map_err(|e| format!("create identity lock dir ({parent:?}): {e}"))?;
        }
    }
    let mut opts = std::fs::OpenOptions::new();
    opts.create(true).read(true).write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let file = opts
        .open(&lock_path)
        .map_err(|e| format!("open identity lock ({lock_path:?}): {e}"))?;
    match file.try_lock() {
        Ok(()) => {
            let mut pid_opts = std::fs::OpenOptions::new();
            pid_opts.create(true).write(true).truncate(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                pid_opts.mode(0o600);
            }
            if let Ok(mut pid_file) = pid_opts.open(&pid_path) {
                use std::io::Write;
                let _ = writeln!(pid_file, "{}", std::process::id());
            }
            Ok(IdentityInstanceLock {
                _file: file,
                pid_path,
            })
        }
        Err(std::fs::TryLockError::WouldBlock) => Err(format!(
            "another lucidd instance is already running for this identity ({lock_path:?})"
        )),
        Err(std::fs::TryLockError::Error(e)) => Err(format!("lock identity ({lock_path:?}): {e}")),
    }
}

fn has_active_relay_circuit(addresses: &[Multiaddr], relay_peer: &PeerId) -> bool {
    let expected = format!("/p2p/{relay_peer}/p2p-circuit");
    addresses
        .iter()
        .any(|addr| addr.to_string().contains(&expected))
}

fn next_relay_backoff(failures: u32, relay_peer: &PeerId) -> std::time::Duration {
    let shift = failures.saturating_sub(1).min(4);
    let base_secs = RELAY_RESERVE_MIN_BACKOFF
        .as_secs()
        .saturating_mul(1_u64 << shift)
        .min(RELAY_RESERVE_MAX_BACKOFF.as_secs());
    // Small deterministic per-peer jitter (0..=4s) avoids synchronized thundering herds.
    let jitter_secs = u64::from(relay_peer.to_bytes().last().copied().unwrap_or(0) % 5);
    std::time::Duration::from_secs(base_secs.saturating_add(jitter_secs))
}

#[derive(Debug, Clone, Default)]
struct BootstrapDnsRefreshConfig {
    domains: Vec<String>,
    allow_fallback: bool,
    static_relay_targets: Vec<(PeerId, String)>,
}

/// Reconcile static (`--relay-peer` / `node.toml`) and DNS-discovered relay
/// targets. A transient empty DNS answer preserves `last_dns_targets` so an
/// intermittent DNS outage never drops working relays; a non-empty fresh DNS
/// answer replaces `last_dns_targets` so relay rotations retire old targets.
type RelayTarget = (PeerId, String);

fn public_bootstrap_targets(relay_targets: &[RelayTarget]) -> Vec<String> {
    relay_targets
        .iter()
        .filter_map(|(_, addr)| addr.strip_suffix("/p2p-circuit").map(str::to_owned))
        .collect()
}

fn public_transport_for_node(
    ephemeral_identity: bool,
    tor_socks5_active: bool,
    effective_mode: NodeMode,
    primary: Arc<Discovery>,
    identity: NodeIdentity,
) -> lucidd::public_guard::EphemeralPublicTransport {
    use lucidd::public_guard::EphemeralPublicTransport;
    if effective_mode == NodeMode::Infrastructure {
        EphemeralPublicTransport::disabled()
    } else if ephemeral_identity {
        EphemeralPublicTransport::primary(primary, identity)
    } else if tor_socks5_active {
        EphemeralPublicTransport::disabled()
    } else {
        EphemeralPublicTransport::dedicated(*primary.local_peer_id())
    }
}

fn reconcile_relay_targets(
    static_targets: &[RelayTarget],
    last_dns_targets: &[RelayTarget],
    fresh_dns_raw: &[String],
    cap: usize,
) -> (Vec<RelayTarget>, Vec<RelayTarget>) {
    let mut parsed_dns = Vec::new();
    let mut seen_dns = HashSet::new();
    for raw in fresh_dns_raw {
        match relay_reservation_target(raw) {
            Ok((peer, addr)) => {
                if seen_dns.insert(peer) {
                    parsed_dns.push((peer, addr));
                }
            }
            Err(error) => {
                tracing::debug!(candidate = %raw, %error, "DNS bootstrap entry is not a relay candidate");
            }
        }
    }
    let active_dns = if parsed_dns.is_empty() {
        last_dns_targets.to_vec()
    } else {
        parsed_dns
    };

    let mut seen = HashSet::new();
    let mut merged = Vec::new();
    for (peer, addr) in static_targets.iter().chain(active_dns.iter()) {
        if !seen.insert(*peer) {
            continue;
        }
        if merged.len() >= cap {
            break;
        }
        merged.push((*peer, addr.clone()));
    }
    (merged, active_dns)
}

struct PublicReachability {
    registry: Arc<ModelRegistry>,
    config: Arc<lucidd::node_config::NodeConfigStore>,
    policy: Arc<PolicyEngine>,
    transport: Arc<lucidd::public_guard::EphemeralPublicTransport>,
    /// Raw local RPC endpoints cannot prove a trusted helper identity.
    may_donate: bool,
    may_donate_capabilities: bool,
}

/// Reconcile public consumption only when the settings gate is available.
/// A busy gate may cover model import/hydration or a compound settings
/// update, so waiting here would stall unrelated relay and circle upkeep.
async fn try_reconcile_public_transport(
    config: &lucidd::node_config::NodeConfigStore,
    transport: &lucidd::public_guard::EphemeralPublicTransport,
    registry: &ModelRegistry,
) -> bool {
    // Share the gate used by HTTP settings and rotation. Never act on a
    // partially committed or stale snapshot, even when skipping a busy tick.
    let Some(_mutation) = config.try_lock_mutations() else {
        return false;
    };
    let enabled = config.public_consume_enabled();
    let _ = transport.reconcile(enabled).await;
    if !enabled {
        registry.clear_public_pool();
    }
    true
}

fn start_reachability_maintenance(
    discovery: Arc<Discovery>,
    mut relay_targets: Vec<(PeerId, String)>,
    mut last_dns_targets: Vec<(PeerId, String)>,
    dns_refresh: BootstrapDnsRefreshConfig,
    register_worker: bool,
    reserve_circuits: bool,
    public: PublicReachability,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let now = tokio::time::Instant::now();
        let mut registration_due = relay_targets
            .iter()
            .map(|(peer, _)| (*peer, now))
            .collect::<std::collections::HashMap<_, _>>();
        let mut discovery_due = relay_targets
            .iter()
            .map(|(peer, _)| (*peer, now))
            .collect::<std::collections::HashMap<_, _>>();
        let mut reserve_due = relay_targets
            .iter()
            .map(|(peer, _)| (*peer, now))
            .collect::<std::collections::HashMap<_, _>>();
        let mut reserve_failures = std::collections::HashMap::<PeerId, u32>::new();
        let mut public_registration_due =
            std::collections::HashMap::<PeerId, tokio::time::Instant>::new();
        let mut public_discovery_due =
            std::collections::HashMap::<PeerId, tokio::time::Instant>::new();
        let mut public_transport_generation = None;
        let mut public_registered = HashSet::<PeerId>::new();
        let mut public_catalog_due = now;
        let mut public_catalog_advertised = false;
        let mut public_capability_advertised = false;
        let mut next_dns_refresh = if relay_targets.is_empty() {
            now + DNS_BOOTSTRAP_EMPTY_RETRY_INTERVAL
        } else {
            now + DNS_BOOTSTRAP_REFRESH_INTERVAL
        };

        loop {
            let now = tokio::time::Instant::now();
            if !dns_refresh.domains.is_empty() && now >= next_dns_refresh {
                let fresh_dns =
                    resolve_dns_bootstrap_peers(&dns_refresh.domains, dns_refresh.allow_fallback)
                        .await;
                let (updated_targets, updated_dns) = reconcile_relay_targets(
                    &dns_refresh.static_relay_targets,
                    &last_dns_targets,
                    &fresh_dns,
                    MAX_RELAY_CLIENT_CANDIDATES,
                );
                if updated_targets != relay_targets {
                    let old_peers: HashSet<PeerId> =
                        relay_targets.iter().map(|(p, _)| *p).collect();
                    let new_peers: HashSet<PeerId> =
                        updated_targets.iter().map(|(p, _)| *p).collect();
                    for (peer, _) in &updated_targets {
                        if !old_peers.contains(peer) {
                            reserve_due.insert(*peer, now);
                            registration_due.insert(*peer, now);
                            discovery_due.insert(*peer, now);
                            public_registration_due.insert(*peer, now);
                            public_discovery_due.insert(*peer, now);
                        }
                    }
                    reserve_due.retain(|peer, _| new_peers.contains(peer));
                    registration_due.retain(|peer, _| new_peers.contains(peer));
                    discovery_due.retain(|peer, _| new_peers.contains(peer));
                    public_registration_due.retain(|peer, _| new_peers.contains(peer));
                    public_discovery_due.retain(|peer, _| new_peers.contains(peer));
                    public_registered.retain(|peer| new_peers.contains(peer));
                    reserve_failures.retain(|peer, _| new_peers.contains(peer));
                    tracing::info!(
                        previous = relay_targets.len(),
                        current = updated_targets.len(),
                        "refreshed relay targets from bootstrap DNS"
                    );
                    relay_targets = updated_targets;
                    public
                        .transport
                        .set_bootstrap_peers(public_bootstrap_targets(&relay_targets))
                        .await;
                }
                last_dns_targets = updated_dns;
                next_dns_refresh = now
                    + if relay_targets.is_empty() {
                        DNS_BOOTSTRAP_EMPTY_RETRY_INTERVAL
                    } else {
                        DNS_BOOTSTRAP_REFRESH_INTERVAL
                    };
            }

            let mut listen_addrs = match discovery.listen_addrs().await {
                Ok(addresses) => addresses,
                Err(error) => {
                    tracing::warn!(%error, "could not inspect relay reservation addresses");
                    Vec::new()
                }
            };

            // Reconcile missing circuit-relay reservations (covers boot-time
            // offline starts and Wi-Fi <-> Cellular ListenerClosed drops).
            // Tor Join-Only clients skip inbound circuit reservations and use
            // relays purely outbound for rendezvous discovery and dialing.
            let now = tokio::time::Instant::now();
            let mut restored_any = false;
            if reserve_circuits {
                for (relay_peer, reservation_addr) in &relay_targets {
                    if has_active_relay_circuit(&listen_addrs, relay_peer) {
                        reserve_failures.remove(relay_peer);
                        continue;
                    }
                    let due = reserve_due.get(relay_peer).copied().unwrap_or(now);
                    if now < due {
                        continue;
                    }
                    match tokio::time::timeout(
                        REACHABILITY_OPERATION_TIMEOUT,
                        discovery.listen(reservation_addr),
                    )
                    .await
                    {
                        Ok(Ok(())) => {
                            reserve_failures.remove(relay_peer);
                            reserve_due.insert(*relay_peer, now + RELAY_RECONCILE_INTERVAL);
                            // Force immediate rendezvous re-registration with the fresh circuit.
                            registration_due.insert(*relay_peer, now);
                            public_registration_due.insert(*relay_peer, now);
                            restored_any = true;
                            tracing::info!(relay = %relay_peer, "circuit-relay reservation restored");
                        }
                        Ok(Err(error)) => {
                            let count = reserve_failures
                                .entry(*relay_peer)
                                .and_modify(|c| *c = c.saturating_add(1))
                                .or_insert(1);
                            let backoff = next_relay_backoff(*count, relay_peer);
                            reserve_due.insert(*relay_peer, now + backoff);
                            tracing::warn!(
                                relay = %relay_peer,
                                retry_in_secs = backoff.as_secs(),
                                %error,
                                "circuit-relay re-reservation failed"
                            );
                        }
                        Err(_) => {
                            let count = reserve_failures
                                .entry(*relay_peer)
                                .and_modify(|c| *c = c.saturating_add(1))
                                .or_insert(1);
                            let backoff = next_relay_backoff(*count, relay_peer);
                            reserve_due.insert(*relay_peer, now + backoff);
                            tracing::warn!(
                                relay = %relay_peer,
                                retry_in_secs = backoff.as_secs(),
                                "circuit-relay re-reservation timed out"
                            );
                        }
                    }
                }
            }
            if restored_any {
                if let Ok(refreshed) = discovery.listen_addrs().await {
                    listen_addrs = refreshed;
                }
            }

            let mut has_relay_address = false;
            if reserve_circuits {
                for address in &listen_addrs {
                    if address.to_string().contains("/p2p-circuit") {
                        has_relay_address = true;
                        if let Err(error) = discovery.add_external_address(address.clone()).await {
                            tracing::debug!(%error, "relay address is not yet externally advertisable");
                        }
                    }
                }
            }

            // Whole-model public donations and consumption are two separate
            // live opt-ins. An empty approved offer set never registers.
            let now = tokio::time::Instant::now();
            let bridge_ready = public.may_donate_capabilities
                && public.config.snapshot().public_bridged_donation_enabled()
                && public.registry.has_public_capability();
            let donate = (public.may_donate || bridge_ready)
                && has_relay_address
                && public.config.public_donate_enabled()
                && !public.policy.remote_compute_paused();
            if donate && (now >= public_catalog_due || bridge_ready != public_capability_advertised)
            {
                match tokio::time::timeout(
                    REACHABILITY_OPERATION_TIMEOUT,
                    public
                        .registry
                        .publish_public_catalog(&public.config.snapshot()),
                )
                .await
                {
                    Ok(Ok(has_models)) => {
                        public_catalog_advertised = has_models;
                        public_capability_advertised = bridge_ready;
                    }
                    Ok(Err(error)) => {
                        tracing::warn!(%error, "public text catalog publication failed");
                        public_catalog_advertised = false;
                        public_capability_advertised = false;
                    }
                    Err(_) => {
                        public_catalog_advertised = false;
                        public_capability_advertised = false;
                    }
                }
                public_catalog_due = now + PUBLIC_CATALOG_REFRESH_INTERVAL;
            }
            if !donate && (public_catalog_advertised || public_capability_advertised) {
                let _ = tokio::time::timeout(
                    REACHABILITY_OPERATION_TIMEOUT,
                    public.registry.withdraw_public_catalog(),
                )
                .await;
                public_catalog_advertised = false;
                public_capability_advertised = false;
                public_catalog_due = now;
            }
            try_reconcile_public_transport(&public.config, &public.transport, &public.registry)
                .await;
            let public_discovery = public.transport.snapshot().await;
            let current_public_generation = public_discovery
                .as_ref()
                .map(|snapshot| snapshot.generation());
            if current_public_generation != public_transport_generation {
                public_discovery_due.clear();
                public_transport_generation = current_public_generation;
            }
            if public_discovery.is_none() {
                public_discovery_due.clear();
            }

            let now = tokio::time::Instant::now();
            for (rendezvous_node, reservation_addr) in &relay_targets {
                let registration_is_due = registration_due
                    .get(rendezvous_node)
                    .is_none_or(|due| now >= *due);
                if register_worker && has_relay_address && registration_is_due {
                    match tokio::time::timeout(
                        REACHABILITY_OPERATION_TIMEOUT,
                        discovery.register_rendezvous(
                            *rendezvous_node,
                            LUCID_RENDEZVOUS_NAMESPACE,
                            Some(RENDEZVOUS_TTL_SECONDS),
                        ),
                    )
                    .await
                    {
                        Ok(Ok(())) => {
                            registration_due.insert(
                                *rendezvous_node,
                                now + std::time::Duration::from_secs(90 * 60),
                            );
                            tracing::info!(
                                relay = %rendezvous_node,
                                namespace = LUCID_RENDEZVOUS_NAMESPACE,
                                "worker rendezvous registration refreshed"
                            );
                        }
                        Ok(Err(error)) => {
                            registration_due
                                .insert(*rendezvous_node, now + REACHABILITY_RETRY_INTERVAL);
                            tracing::warn!(relay = %rendezvous_node, %error, "worker rendezvous registration failed");
                        }
                        Err(_) => {
                            registration_due
                                .insert(*rendezvous_node, now + REACHABILITY_RETRY_INTERVAL);
                            tracing::warn!(relay = %rendezvous_node, "worker rendezvous registration timed out");
                        }
                    }
                }

                let discovery_is_due = discovery_due
                    .get(rendezvous_node)
                    .is_none_or(|due| now >= *due);
                if discovery_is_due {
                    match tokio::time::timeout(
                        REACHABILITY_OPERATION_TIMEOUT,
                        discovery.discover_rendezvous(
                            *rendezvous_node,
                            Some(LUCID_RENDEZVOUS_NAMESPACE),
                            RENDEZVOUS_DISCOVER_LIMIT,
                        ),
                    )
                    .await
                    {
                        Ok(Ok(peers)) => {
                            discovery_due
                                .insert(*rendezvous_node, now + RENDEZVOUS_REFRESH_INTERVAL);
                            tracing::debug!(
                                relay = %rendezvous_node,
                                peers = peers.len(),
                                "bounded rendezvous discovery refreshed"
                            );
                        }
                        Ok(Err(error)) => {
                            discovery_due
                                .insert(*rendezvous_node, now + REACHABILITY_RETRY_INTERVAL);
                            tracing::warn!(relay = %rendezvous_node, %error, "rendezvous discovery failed");
                        }
                        Err(_) => {
                            discovery_due
                                .insert(*rendezvous_node, now + REACHABILITY_RETRY_INTERVAL);
                            tracing::warn!(relay = %rendezvous_node, "rendezvous discovery timed out");
                        }
                    }
                }

                let public_donate = ((public_catalog_advertised && public.may_donate)
                    || (public_capability_advertised && bridge_ready))
                    && public.config.public_donate_enabled()
                    && !public.policy.remote_compute_paused()
                    && has_relay_address;
                if public_donate
                    && public_registration_due
                        .get(rendezvous_node)
                        .is_none_or(|due| now >= *due)
                {
                    let result = tokio::time::timeout(
                        REACHABILITY_OPERATION_TIMEOUT,
                        discovery.register_rendezvous(
                            *rendezvous_node,
                            PUBLIC_POOL_NAMESPACE,
                            Some(RENDEZVOUS_TTL_SECONDS),
                        ),
                    )
                    .await;
                    let success = matches!(result, Ok(Ok(())));
                    public_registration_due.insert(
                        *rendezvous_node,
                        now + if success {
                            std::time::Duration::from_secs(90 * 60)
                        } else {
                            REACHABILITY_RETRY_INTERVAL
                        },
                    );
                    // Track even timed-out requests: the relay may have accepted.
                    public_registered.insert(*rendezvous_node);
                } else if !public_donate && public_registered.remove(rendezvous_node) {
                    public_registration_due.remove(rendezvous_node);
                    let _ = tokio::time::timeout(
                        REACHABILITY_OPERATION_TIMEOUT,
                        discovery.unregister_rendezvous(*rendezvous_node, PUBLIC_POOL_NAMESPACE),
                    )
                    .await;
                }
                if let (Some(snapshot), true) = (
                    public_discovery
                        .as_ref()
                        .filter(|snapshot| snapshot.discovery.is_active()),
                    public.config.public_consume_enabled()
                        && public_discovery_due
                            .get(rendezvous_node)
                            .is_none_or(|due| now >= *due),
                ) {
                    let public_discovery = &snapshot.discovery;
                    // DNS relay additions need an outbound connection; no
                    // circuit reservation is requested from the public swarm.
                    if let Some(addr) = reservation_addr.strip_suffix("/p2p-circuit") {
                        let _ = public_discovery.dial_peer(addr).await;
                    }
                    match tokio::time::timeout(
                        REACHABILITY_OPERATION_TIMEOUT,
                        public_discovery.discover_rendezvous(
                            *rendezvous_node,
                            Some(PUBLIC_POOL_NAMESPACE),
                            RENDEZVOUS_DISCOVER_LIMIT,
                        ),
                    )
                    .await
                    {
                        Ok(Ok(peers)) if public.config.public_consume_enabled() => {
                            let applied = public
                                .registry
                                .refresh_public_pool_peers_via(
                                    *rendezvous_node,
                                    peers,
                                    &public.transport,
                                    snapshot,
                                )
                                .await;
                            // Stale generations never evict live cache entries;
                            // a replacement wakes this loop and starts a sweep.
                            if applied {
                                public_discovery_due.insert(
                                    *rendezvous_node,
                                    now + PUBLIC_DISCOVERY_REFRESH_INTERVAL,
                                );
                            }
                        }
                        _ => {
                            public_discovery_due
                                .insert(*rendezvous_node, now + REACHABILITY_RETRY_INTERVAL);
                        }
                    }
                }
            }
            tokio::select! {
                _ = tokio::time::sleep(RELAY_RECONCILE_INTERVAL) => {},
                _ = public.transport.wait_for_refresh() => {},
                // A pinned model just became warm: republish now.
                _ = public.registry.public_catalog_refresh_requested() => {
                    public_catalog_due = tokio::time::Instant::now();
                },
            }
        }
    })
}

/// Query TXT records at each domain and return the parsed multiaddr
/// strings (one per TXT record). Strings starting with `/` are kept; any
/// other shape is logged and dropped. phase-net's bootstrap-peer parser
/// is the authoritative validator — if a TXT contains garbage with a
/// leading slash, it'll be logged as an invalid multiaddr there.
///
/// Failures are best-effort: a single domain returning NXDOMAIN, SERVFAIL,
/// or timing out logs a warning and the function continues with whatever
/// it did get from other domains.
async fn resolve_dns_bootstrap_peers(domains: &[String], allow_fallback: bool) -> Vec<String> {
    if domains.is_empty() {
        return Vec::new();
    }
    // hickory-resolver 0.26 (SEC-02): the 0.24-era `TokioAsyncResolver::tokio*`
    // free functions were replaced by a builder. `builder_tokio()` reads the
    // system resolv.conf (same source as the old `tokio_from_system_conf`) and
    // `.build()` finalises the resolver. Both can fail, so we collapse them and
    // route any error through the same fail-closed / --dns-fallback gate.
    let resolver = match hickory_resolver::TokioResolver::builder_tokio()
        .and_then(|builder| builder.build())
    {
        Ok(r) => r,
        Err(e) => {
            // SEC-09: failing to load the system resolver config (containers
            // without /etc/resolv.conf, locked-down sandboxes) used to
            // silently fall back to public resolvers, widening the
            // trusted-resolver set without the operator knowing. Now that
            // fallback is gated behind `--dns-fallback`; without it we fail
            // closed and log loudly.
            if !allow_fallback {
                tracing::error!(
                    error = %e,
                    "could not load system DNS config and --dns-fallback not set; \
                     SKIPPING DNS bootstrap (fail-closed). Pass --dns-fallback to \
                     explicitly opt into Cloudflare/Google public resolvers."
                );
                return Vec::new();
            }
            tracing::warn!(
                error = %e,
                "could not load system DNS config; --dns-fallback set, \
                 FALLING BACK TO PUBLIC RESOLVERS (Cloudflare/Google) — \
                 bootstrap records are now trust-on-first-use via a public resolver"
            );
            // 0.26 dropped the `ResolverConfig::cloudflare()` preset; the
            // equivalent is `udp_and_tcp(&config::CLOUDFLARE)` (same 1.1.1.1 /
            // 1.0.0.1 + v6 IP set). Build via the explicit-config builder.
            match hickory_resolver::TokioResolver::builder_with_config(
                hickory_resolver::config::ResolverConfig::udp_and_tcp(
                    &hickory_resolver::config::CLOUDFLARE,
                ),
                hickory_resolver::net::runtime::TokioRuntimeProvider::default(),
            )
            .build()
            {
                Ok(resolver) => resolver,
                Err(error) => {
                    tracing::error!(
                        error = %error,
                        "failed to construct explicitly requested public DNS resolver"
                    );
                    return Vec::new();
                }
            }
        }
    };
    let mut out = Vec::new();
    for domain in domains {
        match resolver.txt_lookup(domain).await {
            Ok(answers) => {
                // Decode every TXT chunk to UTF-8 up front, then filter +
                // cap via the shared helper. SEC-09: require multiaddr shape
                // + a pinned `/p2p/<peer-id>` (a spoofed record can then at
                // most make us dial a host, never impersonate an identity —
                // Noise enforces the pin), and cap per domain so an
                // oversized TXT set can't flood us into dialing thousands.
                // hickory 0.26 (SEC-02): `txt_lookup` now returns a plain
                // `Lookup`; iterate `answers()` and pull TXT rdata via a match
                // (the 0.24 `TxtLookup::iter()` + `record.txt_data()` accessor
                // were removed). `TXT::txt_data` is now a public field. Same
                // flattened set of UTF-8 chunks as before — pure API shape change.
                use hickory_resolver::proto::rr::RData;
                let candidates: Vec<String> = answers
                    .answers()
                    .iter()
                    .filter_map(|record| match &record.data {
                        RData::TXT(txt) => Some(txt.txt_data.to_vec()),
                        _ => None,
                    })
                    .flatten()
                    .filter_map(|chunk| std::str::from_utf8(&chunk).ok().map(|s| s.to_string()))
                    .collect();
                let (accepted, truncated) = collect_valid_bootstrap_addrs(
                    candidates.iter().map(|s| s.as_str()),
                    MAX_BOOTSTRAP_ADDRS_PER_DOMAIN,
                );
                let domain_count = accepted.len();
                out.extend(accepted);
                if truncated {
                    tracing::warn!(
                        domain = %domain,
                        cap = MAX_BOOTSTRAP_ADDRS_PER_DOMAIN,
                        "DNS bootstrap records truncated at cap; extra records dropped"
                    );
                }
                tracing::info!(domain = %domain, count = domain_count, "DNS bootstrap resolved");
            }
            Err(e) => {
                tracing::warn!(domain = %domain, error = %e, "DNS bootstrap lookup failed");
            }
        }
    }
    out
}

fn disable_core_dumps() {
    #[cfg(unix)]
    unsafe {
        let zero = libc::rlimit {
            rlim_cur: 0,
            rlim_max: 0,
        };
        let _ = libc::setrlimit(libc::RLIMIT_CORE, &zero);
        #[cfg(target_os = "linux")]
        {
            let _ = libc::prctl(libc::PR_SET_DUMPABLE, 0, 0, 0, 0);
        }
    }
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    disable_core_dumps();
    // Default to `info` so the per-request lines are visible without needing
    // to set RUST_LOG; respect the env if it's set.
    let filter = tracing_subscriber::EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info,lucidd=debug"));
    tracing_subscriber::fmt().with_env_filter(filter).init();

    let cli = Cli::parse();

    let env_tor_socks5 = std::env::var("LUCID_TOR_SOCKS5").ok();
    if let Some(subcommand) = cli.command {
        if matches!(subcommand, Command::Update { .. })
            && cli
                .tor_socks5
                .as_deref()
                .or(env_tor_socks5.as_deref())
                .is_some_and(|raw| !raw.trim().is_empty())
        {
            return Err(
                "lucidd update uses clearnet GitHub HTTPS and is disabled when --tor-socks5 / LUCID_TOR_SOCKS5 is active"
                    .into(),
            );
        }
        return run_cli_subcommand(
            subcommand,
            cli.identity_path,
            cli.control_token_file,
            cli.node_config,
        )
        .await;
    }

    let tor_socks5_cfg = validate_tor_socks5_cli(&cli, env_tor_socks5.as_deref())?;
    let tor_socks5_active = tor_socks5_cfg.is_some();
    let effective_outbound_only = cli.outbound_only || tor_socks5_active;
    if let Some(tor) = &tor_socks5_cfg {
        tracing::info!(
            proxy = %tor.proxy_addr,
            "fail-closed Tor SOCKS5 Join-Only mode active (direct TCP/QUIC, mDNS, clearnet DNS, local worker, and clearnet downloads disabled)"
        );
    }

    let node_config_store =
        lucidd::node_config::NodeConfigStore::load_or_default(cli.node_config.clone())?;
    let mut node_cfg = node_config_store.snapshot();

    if cli.redundant_verification_permille > 1_000 {
        return Err("--redundant-verification-permille must be in 0..=1000".into());
    }
    if cli
        .blocked_peers
        .len()
        .saturating_add(cli.pinned_peers.len())
        > MAX_OPERATOR_OVERRIDES
    {
        return Err(format!(
            "at most {MAX_OPERATOR_OVERRIDES} combined --block-peer/--pin-peer values are allowed"
        )
        .into());
    }
    if cli.llama_ctx_size == 0 || cli.llama_ctx_size > u32::MAX as usize {
        return Err("--llama-ctx-size must be in 1..=4294967295".into());
    }
    validate_web_gateway_cli(&cli, tor_socks5_active)?;

    let port: u16 = std::env::var("LUCIDD_PORT")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(11434);

    // Bind to localhost by default — the research brief flagged unauth
    // exposure on :11434 as a real gotcha. LUCID M7 will gate any
    // non-loopback bind behind explicit policy.
    let host: String = std::env::var("LUCIDD_HOST").unwrap_or_else(|_| "127.0.0.1".to_string());
    let addr: SocketAddr = format!("{host}:{port}").parse()?;

    validate_http_bind_addr(addr)?;

    // Resolve Auto mode safely: explicit flags always win; zero-flag startup
    // stays consume-only until the user has explicitly granted permission to
    // provide models and pinned a verified llama-server runtime.
    let node_llama_binary_ready = node_cfg.llama_server_binary.as_ref().is_some_and(|path| {
        if path.is_file() {
            true
        } else {
            tracing::warn!(
                path = %path.display(),
                "persisted llama_server_binary in node.toml is missing; falling back to consume-only until runtime is re-installed"
            );
            false
        }
    });
    // Migrate legacy `node.toml` files that recorded `approved_provide_models`
    // before `approved_model_sources` existed: resolve the user's already-
    if let Some(ref artifact_dir) = cli.artifact_dir {
        lucidd::runtime_manager::set_storage_probe_dir(artifact_dir.clone());
    }

    // approved model names from read-only disk discovery so Auto mode boots
    // the local worker instead of silently dropping to ConsumeOnly.
    if cli.mode == NodeMode::Auto
        && !cli.no_local_worker
        && cli.worker.is_none()
        && node_cfg.providing_enabled
        && node_llama_binary_ready
        && node_cfg.model_dirs.is_empty()
        && node_cfg.approved_model_sources.is_empty()
        && !node_cfg.approved_provide_models.is_empty()
    {
        let probe = lucidd::runtime_manager::probe_system(&node_cfg).await;
        let mut backfilled = 0usize;
        match node_config_store.update(|cfg| {
            backfilled = backfill_legacy_approved_sources(cfg, &probe.discovered_models);
            Ok(())
        }) {
            Ok(updated) => {
                if backfilled > 0 {
                    tracing::info!(
                        count = backfilled,
                        "backfilled approved_model_sources for legacy node.toml"
                    );
                }
                node_cfg = updated;
            }
            Err(err) => {
                tracing::warn!(
                    error = %err,
                    "could not persist backfilled approved_model_sources; continuing with existing node.toml"
                );
            }
        }
    }
    let effective_mode = if tor_socks5_active {
        NodeMode::ConsumeOnly
    } else {
        match cli.mode {
            NodeMode::Auto => {
                if cli.no_local_worker {
                    NodeMode::ConsumeOnly
                } else if cli.worker.is_some()
                    || (node_llama_binary_ready
                        && (!node_cfg.model_dirs.is_empty()
                            || !node_cfg.approved_model_sources.is_empty()))
                {
                    NodeMode::Worker
                } else {
                    NodeMode::ConsumeOnly
                }
            }
            other => other,
        }
    };

    let no_local_worker = cli.no_local_worker || effective_mode != NodeMode::Worker;
    if no_local_worker || tor_socks5_active {
        node_config_store.lock_public_donate_disabled();
        node_cfg = node_config_store.snapshot();
    }
    if effective_mode == NodeMode::Infrastructure && cli.external_addresses.is_empty() {
        return Err(
            "--mode infrastructure requires at least one operator-confirmed --external-address"
                .into(),
        );
    }
    if effective_mode != NodeMode::Infrastructure && (cli.no_relay_server || cli.no_autonat_server)
    {
        return Err(
            "--no-relay-server and --no-autonat-server require --mode infrastructure".into(),
        );
    }
    let local_wasm_paths = validate_local_wasm_cli(&cli, effective_mode, tor_socks5_active)?
        .map(|(cfg, artifacts)| (cfg.to_path_buf(), artifacts.to_path_buf()));
    if cli.outbound_only && effective_mode == NodeMode::Infrastructure {
        return Err("--outbound-only cannot be combined with --mode infrastructure".into());
    }
    if cli.listen_addresses.len() > 4 {
        return Err("at most four explicit --listen-address values are allowed".into());
    }
    if cli.outbound_only && !cli.listen_addresses.is_empty() {
        return Err("--outbound-only cannot be combined with --listen-address".into());
    }
    let worker_choice = if no_local_worker {
        None
    } else if let Some(explicit) = cli.worker {
        Some(explicit)
    } else if cli.mode == NodeMode::Auto && node_cfg.llama_server_binary.is_some() {
        Some(WorkerChoice::LlamaCpp)
    } else {
        return Err(
            "--worker is required in worker mode; use --worker llama-cpp or --worker mlx for real inference, or --worker echo only for development/testing"
                .into(),
        );
    };
    // Start the hardware probe now and await it where the local-model fit
    // gate is built, so it overlaps worker setup instead of delaying the API
    // bind. Only llama.cpp activation consults the gate.
    let startup_probe_task = (worker_choice == Some(WorkerChoice::LlamaCpp)).then(|| {
        let cfg = node_cfg.clone();
        tokio::spawn(async move { lucidd::runtime_manager::probe_system(&cfg).await })
    });
    let prepared_mlx_startup = if worker_choice == Some(WorkerChoice::Mlx) {
        Some(prepare_mlx_startup(
            &cli,
            cfg!(all(target_os = "macos", target_arch = "aarch64")),
        )?)
    } else {
        None
    };
    // Tier-1 RPC offload flags fail fast, before any identity, DNS, libp2p,
    // or HTTP listener is opened. Explicit CLI flags always win; otherwise,
    // when the operator opted into `cluster_enabled = true` and saved helper
    // peers in `node.toml`, load them for the local `llama-cpp` worker.
    let (llama_rpc_peers, effective_tensor_split) =
        resolve_effective_rpc_offload(&cli, &node_cfg, worker_choice)?;
    if !llama_rpc_peers.is_empty() && worker_choice != Some(WorkerChoice::LlamaCpp) {
        return Err("--llama-rpc-peers requires a llama-cpp worker (--worker llama-cpp)".into());
    }

    // Persistent identity: libp2p peer-id + receipt signing key derive
    // from this. Default location: ~/.config/phase/identity.key (or the
    // platform equivalent). Persistent so peer-id is stable across
    // restarts — required for any node that wants to be a bootstrap
    // peer, since other nodes will encode the peer-id in their config.
    let mut identity_path: PathBuf = match cli.identity_path.clone() {
        Some(p) => {
            if tor_socks5_active && p.file_name().and_then(|n| n.to_str()) == Some("identity.key") {
                return Err(
                    "--tor-socks5 cannot reuse clearnet identity.key; omit --identity (defaults to tor-identity.key) or supply a dedicated Tor identity path".into(),
                );
            }
            p
        }
        None => {
            let base = default_identity_path()
                .map_err(|e| format!("could not resolve default identity path: {e}"))?;
            if tor_socks5_active {
                base.with_file_name("tor-identity.key")
            } else {
                base
            }
        }
    };
    let (node_identity, _identity_lock, _ephemeral_state_dir) = if cli.ephemeral_identity {
        if effective_mode != NodeMode::ConsumeOnly {
            return Err("--ephemeral-identity requires --mode consume-only".into());
        }
        if cli.alias_replay_state.is_some()
            || cli.control_token_file.is_some()
            || cli.bridge_token_file.is_some()
            || std::env::var_os("LUCID_BRIDGE_TOKEN_FILE").is_some()
            || cli.evidence_store.is_some()
        {
            return Err(
                "--ephemeral-identity cannot be combined with persistent sidecar paths (--alias-replay-state, --control-token-file, --bridge-token-file, --evidence-store, LUCID_BRIDGE_TOKEN_FILE)".into(),
            );
        }
        let dir = tempfile::Builder::new()
            .prefix("lucidd-ephemeral-")
            .tempdir()
            .map_err(|e| format!("create private ephemeral state dir: {e}"))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o700))
                .map_err(|e| format!("harden ephemeral state dir permissions: {e}"))?;
        }
        identity_path = dir.path().join("ephemeral-identity.key");
        tracing::info!("using fresh in-memory ephemeral identity with isolated temporary sidecars");
        (NodeIdentity::generate(), None, Some(dir))
    } else {
        let identity = if effective_mode == NodeMode::Infrastructure && !cli.init_identity {
            NodeIdentity::load(&identity_path).map_err(|e| {
                format!(
                    "infrastructure mode requires an existing identity at {} (run `lucidd init-identity` or pass `--init-identity` once on initial setup): {e}",
                    identity_path.display()
                )
            })?
        } else {
            NodeIdentity::load_or_create(&identity_path)
                .map_err(|e| format!("identity load_or_create({identity_path:?}): {e}"))?
        };
        let lock = acquire_identity_instance_lock(&identity_path)?;
        tracing::info!(
            path = %identity_path.display(),
            "identity loaded (phase-net will log the libp2p peer-id on swarm init)"
        );
        (identity, Some(lock), None)
    };

    // Merge explicit --bootstrap-peer args, persisted node.toml bootstrap_peers
    // fallback, and DNS-resolved records from --bootstrap-dns. In --tor-socks5
    // mode, clearnet DNS bootstrap and clearnet node.toml fallbacks are skipped
    // completely (zero DNS leaks) and only explicit bootstrap/relay peers apply.
    let mut bootstrap_peers = cli.bootstrap_peers.clone();
    let mut active_bootstrap_domains = Vec::new();
    let mut startup_dns_peers = Vec::new();
    if !tor_socks5_active {
        for configured_peer in &node_cfg.bootstrap_peers {
            if !bootstrap_peers
                .iter()
                .any(|existing| existing == configured_peer)
            {
                bootstrap_peers.push(configured_peer.clone());
            }
        }
        let mut bootstrap_domains = cli.bootstrap_dns.clone();
        if !cli.no_default_bootstrap
            && !bootstrap_domains
                .iter()
                .any(|domain| domain == DEFAULT_BOOTSTRAP_DOMAIN)
        {
            bootstrap_domains.push(DEFAULT_BOOTSTRAP_DOMAIN.to_string());
        }
        active_bootstrap_domains = bootstrap_domains.clone();
        let dns_peers = resolve_dns_bootstrap_peers(&bootstrap_domains, cli.dns_fallback).await;
        if !dns_peers.is_empty() {
            tracing::info!(
                total = dns_peers.len(),
                domains = bootstrap_domains.len(),
                "merged DNS-resolved bootstrap peers"
            );
            startup_dns_peers = dns_peers.clone();
            bootstrap_peers.extend(dns_peers);
        }
    }
    let static_bootstrap_peers: Vec<String> = if tor_socks5_active {
        cli.bootstrap_peers.clone()
    } else {
        let mut merged = cli.bootstrap_peers.clone();
        for configured_peer in &node_cfg.bootstrap_peers {
            if !merged.iter().any(|existing| existing == configured_peer) {
                merged.push(configured_peer.clone());
            }
        }
        merged
    };

    // Build the phase-net discovery layer. mDNS may be denied in
    // restricted CI envs — that's expected; the daemon still serves
    // local requests in that case.
    let disc_config = DiscoveryConfig {
        identity: Some(node_identity.clone()),
        bootstrap_peers,
        ..DiscoveryConfig::default()
    };
    let reachability = if effective_mode == NodeMode::Infrastructure {
        ReachabilityConfig {
            role: ReachabilityRole::Infrastructure,
            outbound_only: false,
            autonat_server: !cli.no_autonat_server,
            relay_server: (!cli.no_relay_server).then(RelayServerLimits::default),
            // Explicit infrastructure mode enables the bounded rendezvous
            // handler; ordinary peers never run a rendezvous server.
            rendezvous_server: Some(RendezvousServerLimits::default()),
            ..ReachabilityConfig::default()
        }
    } else {
        ReachabilityConfig {
            outbound_only: effective_outbound_only,
            tor_socks5: tor_socks5_cfg.clone(),
            ..ReachabilityConfig::default()
        }
    };
    let discovery = Arc::new(Discovery::new_with_reachability(disc_config, reachability)?);

    // Start the libp2p listeners — both IPv4 and IPv6 wildcard binds on
    // the configured port. IPv6 matters for residential nodes on dual-
    // stack ISPs (e.g. Sonic) because the public IPv6 is typically
    // routable without any router port-forwarding — the firewall just
    // needs to allow inbound for /tcp/<port>. Port `0` = ephemeral
    // random (the historical default; fine on LAN where mDNS handles
    // discovery). Port `>0` = stable, suitable for WAN bootstrap-peer
    // multiaddrs and for routers that need a known forward port.
    let direct_addresses = if cli.listen_addresses.is_empty() {
        vec![
            format!("/ip4/0.0.0.0/tcp/{}", cli.libp2p_port),
            format!("/ip6/::/tcp/{}", cli.libp2p_port),
            format!("/ip4/0.0.0.0/udp/{}/quic-v1", cli.libp2p_port),
            format!("/ip6/::/udp/{}/quic-v1", cli.libp2p_port),
        ]
    } else {
        cli.listen_addresses.clone()
    };
    let mut direct_listening = false;
    if !effective_outbound_only {
        for address in direct_addresses {
            match discovery.listen(&address).await {
                Ok(()) => direct_listening = true,
                Err(error) => tracing::warn!(%error, "discovery direct listen failed"),
            }
        }
    }
    if effective_mode == NodeMode::Infrastructure && !direct_listening {
        return Err("infrastructure mode could not establish any libp2p listener".into());
    }
    for address in &cli.external_addresses {
        let parsed = address
            .parse()
            .map_err(|error| format!("invalid --external-address {address:?}: {error}"))?;
        discovery.add_external_address(parsed).await?;
    }
    if let Err(e) = discovery.bootstrap().await {
        tracing::warn!(error = %e, "discovery bootstrap failed (continuing)");
    }

    // Model registry, backed by phase-net's Kademlia DHT.
    let transport: Arc<dyn DhtTransport> = Arc::new(PhaseNetDhtTransport::new(discovery.clone()));
    let alias_replay_path = cli
        .alias_replay_state
        .clone()
        .unwrap_or_else(|| identity_sidecar_path(&identity_path, ".alias-replay-state-v1.json"));
    let registry = Arc::new(ModelRegistry::new_with_alias_replay_state(
        node_identity.clone(),
        transport.clone(),
        alias_replay_path,
    )?);
    if matches!(effective_mode, NodeMode::ConsumeOnly) {
        // Consume-only (including Tor Join-Only) permanently suppresses DHT
        // publication so live control mutations can never advertise local models.
        registry.lock_dht_publish_disabled();
    } else if cli.mode == NodeMode::Auto && cli.worker.is_none() && !node_cfg.providing_enabled {
        // Local-only Auto mode keeps verified local models usable locally
        // without publishing aliases or catalogs onto Kademlia until opted in.
        registry.set_dht_publish_enabled(false);
    } else if cli.mode == NodeMode::Auto && cli.worker.is_none() {
        // Auto mode with sharing enabled restricts DHT publication strictly to
        // operator-approved models so private local models are never published
        // on startup scans or subsequent imports.
        registry.set_dht_allowed_models(Some(&node_cfg.approved_provide_models));
    }

    // Operator policy. The engine seeds `~/.config/lucidd/policy.toml`
    // on first run with a fully-commented default.
    let policy = Arc::new(PolicyEngine::load_or_default(cli.policy_config.clone()).await?);
    let public_transport = Arc::new(public_transport_for_node(
        cli.ephemeral_identity,
        tor_socks5_active,
        effective_mode,
        discovery.clone(),
        node_identity.clone(),
    ));

    // Ordinary nodes actively reserve circuit paths and use the same pinned
    // public peers as rendezvous servers. Relay client support is independent
    // of the infrastructure/server role: operators can disable server duties
    // without losing their own NAT traversal path.
    let _reachability_maintenance = if effective_mode != NodeMode::Infrastructure {
        if cli.relay_peers.len() > MAX_RELAY_CLIENT_CANDIDATES {
            return Err(format!(
                "at most {MAX_RELAY_CLIENT_CANDIDATES} explicit --relay-peer values are allowed"
            )
            .into());
        }
        let explicit_count = cli.relay_peers.len();
        let mut raw_static_candidates = cli.relay_peers.clone();
        if !cli.no_bootstrap_relays {
            raw_static_candidates.extend(static_bootstrap_peers);
        }
        let mut static_seen = HashSet::new();
        let mut static_relay_targets = Vec::new();
        for (index, raw) in raw_static_candidates.into_iter().enumerate() {
            let target = relay_reservation_target(&raw);
            let (relay_peer, reservation_addr) = match target {
                Ok(target) => target,
                Err(error) if index < explicit_count => {
                    return Err(format!("invalid --relay-peer {raw:?}: {error}").into());
                }
                Err(error) => {
                    tracing::debug!(candidate = %raw, %error, "bootstrap peer is not a relay candidate");
                    continue;
                }
            };
            if !static_seen.insert(relay_peer) {
                continue;
            }
            if static_relay_targets.len() >= MAX_RELAY_CLIENT_CANDIDATES {
                tracing::warn!(
                    cap = MAX_RELAY_CLIENT_CANDIDATES,
                    "relay candidate set truncated at the client cap"
                );
                break;
            }
            static_relay_targets.push((relay_peer, reservation_addr));
        }
        let dns_refresh_domains = if !tor_socks5_active && !cli.no_bootstrap_relays {
            active_bootstrap_domains
        } else {
            Vec::new()
        };
        let initial_dns_raw = if !cli.no_bootstrap_relays {
            startup_dns_peers
        } else {
            Vec::new()
        };
        let (relay_targets, last_dns_targets) = reconcile_relay_targets(
            &static_relay_targets,
            &[],
            &initial_dns_raw,
            MAX_RELAY_CLIENT_CANDIDATES,
        );
        public_transport
            .set_bootstrap_peers(public_bootstrap_targets(&relay_targets))
            .await;
        if let Err(error) = public_transport
            .reconcile(node_cfg.public_consume_enabled)
            .await
        {
            tracing::warn!(%error, "public consumption transport unavailable");
        }
        if !tor_socks5_active {
            for (relay_peer, reservation_addr) in &relay_targets {
                match discovery.listen(reservation_addr).await {
                    Ok(()) => {
                        tracing::info!(relay = %relay_peer, "circuit-relay reservation requested");
                    }
                    Err(error) => {
                        tracing::warn!(
                            relay = %relay_peer,
                            %error,
                            "initial circuit-relay reservation request failed; maintenance will retry"
                        );
                    }
                }
            }
        }
        Some(start_reachability_maintenance(
            discovery.clone(),
            relay_targets,
            last_dns_targets,
            BootstrapDnsRefreshConfig {
                domains: dns_refresh_domains,
                allow_fallback: cli.dns_fallback,
                static_relay_targets,
            },
            !no_local_worker && cli.register_public_rendezvous,
            !tor_socks5_active,
            PublicReachability {
                registry: registry.clone(),
                config: node_config_store.clone(),
                policy: policy.clone(),
                transport: public_transport.clone(),
                may_donate_capabilities: !no_local_worker
                    && !tor_socks5_active
                    && matches!(cli.mode, NodeMode::Auto | NodeMode::Worker),
                may_donate: matches!(
                    worker_choice,
                    Some(WorkerChoice::LlamaCpp | WorkerChoice::Mlx)
                ) && cli.llama_rpc_servers.is_empty(),
            },
        ))
    } else {
        None
    };

    match policy.reconcile_approved_provide_models(
        node_cfg.providing_enabled,
        &node_cfg.approved_provide_models,
    ) {
        Ok(added) if added > 0 => {
            tracing::info!(
                added,
                "reconciled approved_provide_models into policy.toml serve_models"
            );
        }
        Ok(_) => {}
        Err(err) => {
            tracing::warn!(
                error = %err,
                "could not persist reconciled serve_models to policy.toml"
            );
        }
    }
    let consumer = lucidd::consumer::ConsumerControl::open_with_bridge_token(
        node_identity.clone(),
        transport,
        policy.clone(),
        identity_sidecar_path(&identity_path, ".enrollment-v1.json"),
        cli.control_token_file
            .clone()
            .unwrap_or_else(|| identity_sidecar_path(&identity_path, ".control-token")),
        cli.bridge_token_file
            .clone()
            .or_else(|| std::env::var_os("LUCID_BRIDGE_TOKEN_FILE").map(PathBuf::from))
            .unwrap_or_else(|| {
                identity_path.with_file_name(if tor_socks5_active {
                    "tor-bridge.token"
                } else {
                    "bridge.token"
                })
            }),
    )?;
    consumer.bridge_registry().spawn_expiry_task();
    let _enrollment_server = consumer.spawn_server();
    let public_bridge = consumer.bridge_registry().clone();
    let public_bridge_config = node_config_store.clone();
    registry.set_public_capability_presence(Arc::new(move || {
        public_bridge_config
            .snapshot()
            .public_bridged_donation_enabled()
            && public_bridge.all_candidates().iter().any(|candidate| {
                candidate.descriptor.share_scope == phase_protocol::ShareScope::PublicPool
                    && candidate.descriptor.public_share_eligible
            })
    }));
    // Always include enrolled trusted-circle issuers as direct catalog
    // publishers so clients discover their circle providers' models even if
    // WAN Kademlia provider-set discovery misses or times out.
    let consumer_for_catalog = consumer.clone();
    registry.set_known_publishers_provider(Arc::new(move || {
        consumer_for_catalog
            .authorized_issuers()
            .into_iter()
            .filter_map(|key| lucidd::registry::peer_id_from_ed25519_pubkey(&key).ok())
            .collect()
    }));

    // Llama execution is rooted in verified content, never directly in the
    // operator's mutable source directory. Consume-only nodes also get a
    // persistent store so `/api/pull` can cache/resume content without
    // falsely claiming to have an inference worker loaded.
    let source_model_dir = if worker_choice == Some(WorkerChoice::LlamaCpp) {
        cli.model_dir
            .clone()
            .or_else(|| node_cfg.model_dirs.first().cloned())
            .or_else(|| {
                node_cfg
                    .approved_model_sources
                    .first()
                    .and_then(|s| s.path.parent().map(PathBuf::from))
            })
    } else {
        None
    };
    if worker_choice == Some(WorkerChoice::LlamaCpp)
        && source_model_dir.is_none()
        && node_cfg.approved_model_sources.is_empty()
    {
        return Err("--model-dir is required with --worker llama-cpp".into());
    }
    let needs_content_store = source_model_dir.is_some()
        || effective_mode == NodeMode::ConsumeOnly
        || cli.serve_model_content
        || node_cfg.serve_model_content
        || cli.artifact_dir.is_some();
    let content_storage = if needs_content_store {
        let artifact_dir = cli
            .artifact_dir
            .clone()
            .or_else(|| {
                source_model_dir
                    .as_ref()
                    .map(|source| source.join(".phase-artifacts"))
            })
            .or_else(|| dirs::data_local_dir().map(|base| base.join("lucidd").join("artifacts")))
            .ok_or("could not resolve a persistent content-store directory; pass --artifact-dir")?;
        let verified_model_dir = artifact_dir.join("verified-models");
        let artifact_store = Arc::new(ArtifactStore::new(artifact_dir)?);
        std::fs::create_dir_all(&verified_model_dir)?;
        Some((verified_model_dir, artifact_store))
    } else {
        None
    };

    // Optional local worker.
    let mut local_worker_uses_rpc_offload = false;
    let mut rpc_traffic_tracker: Option<Arc<lucidd::worker_llama::rpc_peers::RpcTrafficTracker>> =
        None;
    // Live residency of the local worker's models, for `/api/ps`. Echo and
    // consume-only nodes hold no model processes, so theirs stays empty.
    let mut resident_models = lucidd::worker_llama::ResidentModels::none();
    // Automatic slice planning (Wave 4 slice quorums): shared by the worker,
    // the router and the HTTP layer; driven by the engine started below.
    let mut cluster_quorum: Option<lucidd::cluster::quorum::QuorumHandle> = None;
    // Defer multi-GB GGUF SHA-256 verification and catalog restoration until
    // right after loopback HTTP binds so desktop/CLI clients connect in <1s.
    struct DeferredLlamaHydration {
        model_dir: PathBuf,
        verified_model_dir: PathBuf,
        artifact_store: Arc<ArtifactStore>,
        scan_dirs: Vec<PathBuf>,
        approved_sources: Vec<lucidd::node_config::ApprovedModelSource>,
    }
    let mut deferred_llama_hydration: Option<DeferredLlamaHydration> = None;
    let mut model_activator: Option<ModelActivator> = None;
    // The llama.cpp worker whose pinned models are kept warm once the shared
    // GPU queue exists (it gates each background warm load).
    let mut keep_warm_worker: Option<Arc<LlamaCppWorker>> = None;
    let local_worker: Option<Arc<dyn DynWorker>> = if no_local_worker {
        tracing::info!(
            mode = ?effective_mode,
            "consume-only / relay node (no local worker loaded)"
        );
        None
    } else {
        match worker_choice.ok_or("worker selection missing after validation")? {
            WorkerChoice::Echo => {
                tracing::info!("worker: echo (no GPU, reverses input)");
                // EchoWorker handles every model_id (it doesn't care
                // about the weights). Advertise a synthetic "echo"
                // entry in the registry so the router's "local has
                // model" check resolves on common Ollama CLI calls.
                //
                // Echo has no content artifact, so its explicit development
                // advertisement uses a clearly non-production name hash.
                // Production alias/pull paths never synthesize this value.
                let echo_cid = lucidd::ModelCid::development_name_hash("echo");
                let caps =
                    lucidd::ModelCapabilities::now("echo", echo_cid, "none", 8192, 16, "echo");
                if let Err(e) = registry.advertise_loaded(caps).await {
                    tracing::warn!(error = %e, "failed to advertise synthetic echo entry");
                }
                let sequence = SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .unwrap_or_default()
                    .as_millis()
                    .min(u128::from(u64::MAX)) as u64;
                let echo_alias =
                    lucidd::AliasRecord::new("echo", echo_cid, "phase-echo", 1, sequence.max(1))?;
                registry.publish_alias(echo_alias).await?;
                // SEC-05: the worker signs receipts, and a peer verifying a
                // relayed receipt binds `worker_pubkey -> delivering PeerId`.
                // So the worker MUST sign with THIS node's identity (the same
                // key its libp2p PeerId derives from) — a random worker key
                // would make every peer-served receipt fail the bind check.
                Some(Arc::new(EchoWorker {
                    identity: node_identity.clone(),
                    ..EchoWorker::new()
                }) as Arc<dyn DynWorker>)
            }
            WorkerChoice::LlamaCpp => {
                let model_dir = source_model_dir
                    .as_ref()
                    .cloned()
                    .ok_or("llama.cpp source model directory was not initialized")?;
                let (verified_model_dir, artifact_store) = content_storage
                    .as_ref()
                    .cloned()
                    .ok_or("verified model content store was not initialized")?;
                let n_gpu_layers = if cli.llama_n_gpu_layers < 0 {
                    i32::MAX
                } else {
                    cli.llama_n_gpu_layers
                };

                // SEC-04 (L8): resolve the llama-server binary to an
                // absolute, existing path at startup. The default
                // `--llama-server-binary llama-server` relies on the
                // inherited `$PATH` — a binary-hijack vector. Canonicalize
                // it (which also fails fast if it's missing) and require the
                // result to be absolute so the spawn never PATH-resolves.
                let configured_server_binary = cli
                    .llama_server_binary
                    .as_ref()
                    .or(node_cfg.llama_server_binary.as_ref())
                    .ok_or(
                        "--llama-server-binary is required with --worker llama-cpp and must be an absolute trusted path",
                    )?;
                if !configured_server_binary.is_absolute() {
                    return Err("--llama-server-binary must be an absolute trusted path".into());
                }
                let server_binary_path = configured_server_binary.canonicalize().map_err(|e| {
                    format!(
                        "--llama-server-binary {:?} must be an existing regular executable path: {e}",
                        configured_server_binary
                    )
                })?;
                if cli.llama_server_binary.is_none() {
                    if let Some(expected_sha) = &node_cfg.llama_server_sha256 {
                        let actual_sha =
                            lucidd::runtime_manager::sha256_file_hex(&server_binary_path)?;
                        if !actual_sha.eq_ignore_ascii_case(expected_sha) {
                            return Err(format!(
                                "pinned llama-server SHA-256 mismatch for {} (expected {}, got {})",
                                server_binary_path.display(),
                                expected_sha,
                                actual_sha
                            )
                            .into());
                        }
                    }
                }
                if !server_binary_path.is_absolute() {
                    return Err(format!(
                        "--llama-server-binary resolved to a non-absolute path: {}",
                        server_binary_path.display()
                    )
                    .into());
                }
                let server_metadata = std::fs::metadata(&server_binary_path).map_err(|error| {
                    format!(
                        "cannot inspect --llama-server-binary {}: {error}",
                        server_binary_path.display()
                    )
                })?;
                if !server_metadata.is_file() {
                    return Err("--llama-server-binary must be a regular file".into());
                }
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt;
                    if server_metadata.permissions().mode() & 0o111 == 0 {
                        return Err("--llama-server-binary is not executable".into());
                    }
                }

                // Validate configured scan directories fail-fast at startup, then
                // defer multi-GB SHA-256 verification + catalog restoration until
                // immediately after loopback HTTP binds so clients connect in <1s.
                {
                    let (scan_dirs, approved_sources) =
                        startup_import_sources(cli.model_dir.as_deref(), &node_cfg);
                    for dir in &scan_dirs {
                        std::fs::read_dir(dir).map_err(|error| {
                            format!("cannot read --model-dir {}: {error}", dir.display())
                        })?;
                    }
                    deferred_llama_hydration = Some(DeferredLlamaHydration {
                        model_dir,
                        verified_model_dir: verified_model_dir.clone(),
                        artifact_store,
                        scan_dirs,
                        approved_sources,
                    });
                }

                let extra_env = llama_runtime_extra_env(&server_binary_path);
                // Flags were validated by `validate_llama_rpc_cli` at startup;
                // the worker re-validates them before every spawn.
                // Enrolled-peer layer offload: every llama-server spawn gets its
                // own loopback proxy per peer, tunnelled over
                // /phase/shard-rpc/1.0.0 (see `worker_llama::rpc_peers`).
                let rpc_peer_offload = if llama_rpc_peers.is_empty() {
                    None
                } else {
                    let offload = lucidd::worker_llama::rpc_peers::RpcPeerOffload::new(
                        discovery.clone(),
                        llama_rpc_peers.clone(),
                        lucidd::worker_llama::rpc_peers::RpcPeerTunnelConfig::default(),
                    )?
                    .with_peer_enrollment({
                        let consumer = consumer.clone();
                        let policy = policy.clone();
                        move |peer| consumer.authorized_circle_peers(&policy).contains(peer)
                    });
                    rpc_traffic_tracker = Some(offload.traffic_tracker());
                    Some(offload)
                };
                let uses_rpc = !cli.llama_rpc_servers.is_empty() || rpc_peer_offload.is_some();
                let model_load_timeout = if uses_rpc {
                    // First-time cold streaming of multi-10-GB models over LAN/Wi-Fi
                    // can exceed 5 min before `ggml-rpc-server -c` caches tensors on disk.
                    std::time::Duration::from_secs(900)
                } else {
                    LlamaCppConfig::default().model_load_timeout
                };
                if uses_rpc && !node_config_store.snapshot().cluster_enabled {
                    tracing::warn!(
                        rpc_servers = cli.llama_rpc_servers.len(),
                        rpc_peers = llama_rpc_peers.len(),
                        "trusted-circle RPC layer offload is configured but cluster_enabled = false: every llama-cpp job is refused until the trusted-circle opt-in is enabled in node.toml / settings"
                    );
                }
                // Slice planning manages this worker when cluster mode is on,
                // no manual split is set, and no CLI offload flags override
                // `node.toml`.
                let startup_cfg = node_config_store.snapshot();
                if startup_cfg.cluster_enabled
                    && startup_cfg.cluster_split_mode()
                        == lucidd::node_config::ClusterSplitMode::Auto
                    && cli.llama_rpc_servers.is_empty()
                    && cli.llama_rpc_peers.is_empty()
                    && cli.llama_tensor_split.is_none()
                {
                    let quorum_handle = lucidd::cluster::quorum::QuorumHandle::new(
                        lucidd::cluster::quorum::QuorumSettings {
                            local_peer: *discovery.local_peer_id(),
                            helpers: llama_rpc_peers.clone(),
                            ctx_size: cli.llama_ctx_size as u32,
                            kv_cache_q8: cli.llama_kv_cache_q8,
                        },
                    );
                    quorum_handle.set_spread_mode(startup_cfg.cluster_spread_mode);
                    quorum_handle.set_pause_on_relayed(startup_cfg.cluster_pause_on_relayed);
                    quorum_handle.set_exclude_local(startup_cfg.cluster_exclude_local);
                    cluster_quorum = Some(quorum_handle);
                }
                let config = LlamaCppConfig {
                    server_binary_path,
                    model_dir: verified_model_dir,
                    default_n_gpu_layers: n_gpu_layers,
                    default_context_size: cli.llama_ctx_size,
                    model_load_timeout,
                    extra_env,
                    rpc_servers: cli.llama_rpc_servers.clone(),
                    rpc_peer_offload,
                    tensor_split: effective_tensor_split.clone(),
                    kv_cache_q8: cli.llama_kv_cache_q8,
                    cluster_quorum: cluster_quorum.clone(),
                    slice_hydration: Some(lucidd::worker_llama::SliceHydrationContext {
                        cache_dir: cli
                            .artifact_dir
                            .clone()
                            .unwrap_or_else(lucidd::shard_worker::default_slice_cache_dir),
                        node_config: node_config_store.clone(),
                        tor_mode: tor_socks5_active,
                    }),
                    // Layer offload ships prompt-derived activations to RPC
                    // peers, so it follows the live `cluster_enabled` opt-in.
                    rpc_cluster_gate: Some(lucidd::worker_llama::RpcClusterGate::from_node_config(
                        node_config_store.clone(),
                    )),
                    public_cluster_gate: Some({
                        let store = node_config_store.clone();
                        lucidd::worker_llama::RpcClusterGate::new(move || {
                            store.snapshot().public_cluster_donation_enabled()
                        })
                    }),
                    // Operator keep-warm pins: resolved live against verified
                    // local models, never under Tor, never reloaded while paused.
                    keep_warm: Some({
                        use lucidd::worker_llama::keep_warm::{
                            resolve_keep_warm_targets, KeepWarmPins,
                        };
                        let store = node_config_store.clone();
                        let registry = registry.clone();
                        let policy = policy.clone();
                        let catalog = registry.clone();
                        KeepWarmPins::new(move || {
                            let config = store.snapshot();
                            let registry = registry.clone();
                            let paused = policy.remote_compute_paused();
                            Box::pin(async move {
                                let mut local = Vec::new();
                                if !tor_socks5_active && config.cluster_keep_warm_active() {
                                    for model in registry.local_installed_async().await {
                                        local.push((model.model_id, model.model_cid.to_hex()));
                                    }
                                    for caps in registry.local_models_async().await {
                                        local.push((caps.model_id, caps.model_cid.to_hex()));
                                    }
                                }
                                resolve_keep_warm_targets(&config, local, paused, tor_socks5_active)
                            })
                        })
                        .with_changes(node_config_store.subscribe_changes())
                        .with_on_warm(move || catalog.request_public_catalog_refresh())
                    }),
                    ..Default::default()
                };
                tracing::info!(?config, "worker: llama-cpp");
                // SEC-05: sign receipts with THIS node's identity so a peer
                // verifying a relayed receipt can bind worker_pubkey -> our
                // PeerId (a random key would fail that bind). See the echo arm.
                let worker_identity = node_identity.clone();
                let worker = Arc::new(LlamaCppWorker::new(worker_identity, config));
                let public_worker = Arc::downgrade(&worker);
                registry.set_public_text_placement_provider(Arc::new(move |cid| {
                    public_worker.upgrade().map_or(
                        lucidd::registry::PublicTextPlacement::Unavailable,
                        |worker| worker.public_text_placement(cid),
                    )
                }));
                let llama_for_activate = worker.clone();
                model_activator = Some(Arc::new(move |op: ModelActivationOp| {
                    let worker = llama_for_activate.clone();
                    Box::pin(async move {
                        match op {
                            ModelActivationOp::Activate {
                                model_cid,
                                local_only,
                                unload_others,
                            } => {
                                worker
                                    .activate_model(&model_cid, local_only, unload_others)
                                    .await
                            }
                            ModelActivationOp::UnloadIdle => {
                                worker.unload_idle_other_models(None).await;
                                Ok(())
                            }
                            ModelActivationOp::UnloadForImage => worker.unload_for_image().await,
                            ModelActivationOp::Cancel => {
                                worker.cancel_current_load();
                                Ok(())
                            }
                        }
                    })
                }));
                // Retire loaded models whose slice plan changes.
                let _cluster_plan_watcher = worker.watch_cluster_plans();
                // Unload idle models to release local and helper GPU memory.
                let _idle_model_watcher = worker.watch_idle_models();
                keep_warm_worker = Some(worker.clone());
                resident_models = worker.resident_models_handle();
                local_worker_uses_rpc_offload = worker.uses_rpc_layer_offload();
                if local_worker_uses_rpc_offload {
                    tracing::info!(
                        trust_label = worker.execution_trust_label(),
                        "local llama-cpp worker uses trusted-circle RPC layer offload"
                    );
                }
                if !llama_rpc_peers.is_empty() {
                    tracing::info!(
                        peers = ?llama_rpc_peers,
                        "trusted-circle RPC layer offload tunnels to enrolled peers over /phase/shard-rpc/1.0.0"
                    );
                }
                Some(worker as Arc<dyn DynWorker>)
            }
            WorkerChoice::Mlx => {
                let prepared = prepared_mlx_startup
                    .ok_or("MLX startup configuration missing after successful preflight")?;
                let context_length = prepared
                    .metadata
                    .context_length
                    .ok_or("MLX context length missing after successful preflight")?;
                let worker = MlxWorker::new(node_identity.clone(), prepared.config)?;
                worker.preload().await?;
                resident_models = worker.resident_models_handle();
                let metadata = worker.bundle_metadata();
                if metadata != prepared.metadata {
                    return Err(
                        "MLX bundle metadata changed between preflight and worker construction"
                            .into(),
                    );
                }

                let caps = lucidd::ModelCapabilities::now(
                    prepared.alias.clone(),
                    worker.model_cid(),
                    worker.bundle_format(),
                    context_length,
                    worker.advertised_capacity(),
                    "mlx",
                );
                registry.advertise_loaded(caps).await?;
                let sequence = SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .unwrap_or_default()
                    .as_millis()
                    .min(u128::from(u64::MAX)) as u64;
                registry
                    .publish_alias(lucidd::AliasRecord::new(
                        &prepared.alias,
                        worker.model_cid(),
                        worker.bundle_format(),
                        metadata.total_bytes,
                        sequence.max(1),
                    )?)
                    .await?;
                tracing::info!(
                    model = %prepared.alias,
                    cid = %worker.model_cid().to_hex(),
                    bundle_files = metadata.file_count,
                    bundle_bytes = metadata.total_bytes,
                    runtime_sha256 = ?worker.runtime_executable_sha256(),
                    runtime_attestation = worker.runtime_attestation(),
                    hardware_acceptance = worker.hardware_acceptance(),
                    port_binding = worker.port_binding_status(),
                    "worker: mlx"
                );
                Some(Arc::new(worker) as Arc<dyn DynWorker>)
            }
        }
    };

    // One set of execution slots for everything that runs on the local
    // worker: this node's own HTTP requests and v1/v2 relay jobs from peers
    // queue fairly on it instead of double-booking the backend. GPU workers
    // get one slot; echo has no backend to protect.
    let rpc_workload_gate = lucidd::shard_worker::RpcWorkloadGate::default();
    let image_execution_enabled = !tor_socks5_active
        && !cli.no_local_worker
        && matches!(cli.mode, NodeMode::Auto | NodeMode::Worker)
        && worker_choice != Some(WorkerChoice::Mlx);
    // Even a bridge-only node must share one execution queue between its
    // native API and registered local capability workers.
    let slot_queue: Option<Arc<SlotQueue>> =
        (local_worker.is_some() || image_execution_enabled || addr.ip().is_loopback()).then(|| {
            let max_active_slots = if worker_choice == Some(WorkerChoice::Echo) {
                ECHO_MAX_ACTIVE_SLOTS
            } else {
                SlotQueueConfig::default().max_active_slots
            };
            SlotQueue::with_policy(
                SlotQueueConfig {
                    max_active_slots,
                    ..SlotQueueConfig::default()
                },
                policy.clone(),
            )
        });

    // Re-warm pinned models. Each background load takes an atomic,
    // non-preempting idle GPU slot that immediately yields if foreground Local
    // or Trusted Circle demand arrives.
    let _pinned_model_watcher = keep_warm_worker.take().and_then(|worker| {
        let queue = slot_queue.clone();
        worker.watch_pinned_cluster_models(Some(Arc::new(move || {
            let queue = queue.as_ref()?;
            let permit = queue.try_acquire_background_idle()?;
            let preempt = permit.preemption_signal();
            Some(lucidd::worker_llama::keep_warm::KeepWarmPermit::new(
                Box::new(permit),
                preempt,
            ))
        })))
    });

    // Metadata-only Activity Monitor telemetry shared across local HTTP calls
    // and inbound Trusted Circle relay jobs. Never records prompts or PeerIds.
    let monitor_telemetry = Arc::new(TelemetryTracker::default());

    // Register the inbound peer-relay handler so other peers can ask us
    // to serve work. Only installed when we have a local worker —
    // consume-only nodes can't help anyone.
    let mut inference_stream_handler: Option<phase_net::JobRelayStreamHandler> = None;
    if let (Some(worker), Some(queue)) = (local_worker.clone(), slot_queue.clone()) {
        let auto_providing_gate =
            (cli.mode == NodeMode::Auto && cli.worker.is_none()).then(|| node_config_store.clone());
        let handlers = make_inbound_relay_handlers_with_public_config(
            worker,
            registry.clone(),
            policy.clone(),
            queue,
            monitor_telemetry.clone(),
            local_worker_uses_rpc_offload,
            auto_providing_gate,
            node_config_store.clone(),
        );
        if let Err(e) = discovery.set_job_relay_handler(Some(handlers.batch)).await {
            tracing::warn!(error = %e, "set_job_relay_handler failed");
        }
        inference_stream_handler = Some(handlers.stream.clone());
        if let Err(e) = discovery.set_job_relay_stream_handler(Some(handlers.stream)) {
            tracing::warn!(error = %e, "set_job_relay_stream_handler failed");
        }
    }
    // Trusted Circle PLASM sharing replaces the handler below with a workload
    // router, once the operator's WASM engine is built.
    let circle_discovery = discovery.clone();

    // Install the opt-in Tier-1 Trusted-Circle shard stage handler only when
    // an operator explicitly configures a local loopback stage bridge port.
    // Even then, inbound requests remain rejected unless `cluster_enabled = true`
    // in `node.toml` AND the caller is explicitly authorized.
    if let Some(bridge_port) = cli.shard_stage_bridge_port {
        let executor = lucidd::shard_worker::LoopbackStageBridgeExecutor::new(
            bridge_port,
            std::time::Duration::from_secs(60),
        )?;
        let shard_handler = lucidd::shard_worker::make_opt_in_inbound_shard_stage_handler(
            Arc::new(node_identity.clone()),
            *discovery.local_peer_id(),
            policy.clone(),
            node_config_store.clone(),
            Arc::new(executor),
        );
        discovery.set_shard_stage_handler(Some(shard_handler))?;
        tracing::info!(
            loopback_port = bridge_port,
            cluster_enabled = node_config_store.snapshot().cluster_enabled,
            "registered opt-in Tier-1 Trusted-Circle shard stage handler"
        );
    }

    // Provider side of Tier-1 layer offload: bridge enrolled peers' shard-rpc
    // tunnels to the operator's loopback ggml-rpc-server. Installed only when
    // the operator configures the bridge port; every tunnel is still refused
    // unless `cluster_enabled = true` and the caller is enrolled, and live
    // tunnels drop as soon as either stops holding.
    // Without a manual bridge port, lucidd runs the pinned ggml-rpc-server
    // itself, on demand, only while `cluster_enabled` is on.
    // SHA-256 of the pinned RPC server lucidd manages, for capacity offers.
    let mut managed_rpc_sha256: Option<String> = None;
    let managed_shard_rpc = if tor_socks5_active {
        None
    } else if let Some(bridge_port) = cli.shard_rpc_bridge_port {
        let shard_rpc_handler =
            lucidd::shard_worker::make_opt_in_inbound_shard_rpc_handler_with_gate(
                policy.clone(),
                node_config_store.clone(),
                bridge_port,
                rpc_workload_gate.clone(),
            )?;
        discovery.set_shard_rpc_handler(Some(shard_rpc_handler))?;
        let dedup_handler =
            lucidd::shard_worker::make_opt_in_inbound_shard_rpc_dedup_handler_with_gate(
                policy.clone(),
                node_config_store.clone(),
                bridge_port,
                lucidd::shard_worker::default_slice_cache_dir(),
                rpc_workload_gate.clone(),
            )?;
        discovery.set_shard_rpc_dedup_handler(Some(dedup_handler))?;
        tracing::info!(
            loopback_port = bridge_port,
            cluster_enabled = node_config_store.snapshot().cluster_enabled,
            "registered opt-in Tier-1 Trusted-Circle shard rpc v1/v2 bridge"
        );
        None
    } else {
        let config = node_owner_uid(&identity_path)
            .map_err(|error| format!("cannot inspect the identity key's owner: {error}"))
            .and_then(|owner| managed_shard_rpc_config(&cli, &node_cfg, owner));
        match config {
            Ok(mut config) => {
                tracing::info!(
                    binary = %config.binary.path().display(),
                    sha256 = config.binary.sha256(),
                    cluster_enabled = node_cfg.cluster_enabled,
                    "armed auto-managed ggml-rpc-server: it runs on 127.0.0.1 only while cluster_enabled is on"
                );
                config.workload_gate = rpc_workload_gate.clone();
                // Both capacity offers and the quorum coordinator use this fingerprint.
                managed_rpc_sha256 = Some(lucidd::runtime_manager::rpc_runtime_tag_digest_for_tag(
                    config.binary.tag(),
                    config.binary.sha256(),
                ));
                Some(lucidd::shard_worker::ManagedShardRpcProvider::start(
                    discovery.clone(),
                    policy.clone(),
                    node_config_store.clone(),
                    config,
                ))
            }
            Err(reason) => {
                if node_cfg.cluster_enabled {
                    tracing::warn!(%reason, "cluster_enabled is on but the auto-managed ggml-rpc-server is unavailable; this node will not serve shard rpc tunnels");
                } else {
                    tracing::debug!(%reason, "auto-managed ggml-rpc-server unavailable");
                }
                None
            }
        }
    };

    // The router itself. Evidence is local, privacy-minimal, and bound to the
    // same persistent PeerId used for transport and receipts. Redundant checks
    // remain disabled unless the operator supplies a non-zero sample cap.
    let evidence_path = cli
        .evidence_store
        .clone()
        .unwrap_or_else(|| identity_sidecar_path(&identity_path, ".reputation-evidence-v1.log"));
    let evidence = Arc::new(EvidenceRuntime::open(
        evidence_path,
        *discovery.local_peer_id(),
    )?);
    let mut configured_overrides = HashSet::new();
    for raw in &cli.pinned_peers {
        let peer: PeerId = raw
            .parse()
            .map_err(|_| format!("invalid --pin-peer PeerId {raw:?}"))?;
        configured_overrides.insert(peer);
        evidence.set_operator_override(
            peer,
            OperatorOverride {
                pinned: true,
                blocked: false,
            },
        )?;
    }
    for raw in &cli.blocked_peers {
        let peer: PeerId = raw
            .parse()
            .map_err(|_| format!("invalid --block-peer PeerId {raw:?}"))?;
        configured_overrides.insert(peer);
        evidence.set_operator_override(
            peer,
            OperatorOverride {
                pinned: false,
                blocked: true,
            },
        )?;
    }
    if !configured_overrides.is_empty() {
        tracing::info!(
            peers = configured_overrides.len(),
            "local reputation overrides configured"
        );
    }
    let _evidence_compaction_task = {
        let evidence = evidence.clone();
        tokio::spawn(async move {
            let mut interval = tokio::time::interval(std::time::Duration::from_secs(60 * 60));
            interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            loop {
                interval.tick().await;
                match evidence.compact_retaining(DEFAULT_EVIDENCE_RETENTION).await {
                    Ok(removed) if removed > 0 => {
                        tracing::info!(removed, "expired execution evidence compacted");
                    }
                    Ok(_) => {}
                    Err(error) => {
                        tracing::error!(%error, "execution evidence compaction failed");
                    }
                }
            }
        })
    };
    let redundant_config = RedundantVerificationConfig {
        enabled: cli.redundant_verification_permille > 0,
        sample_cap_permille: cli.redundant_verification_permille,
    };
    let canary_qualifier = Arc::new(
        lucidd::public_guard::CanaryQualifier::new(lucidd::public_guard::CanaryConfig::default())
            .map_err(|e| format!("failed to initialize canary qualifier: {e}"))?,
    );
    let router = LucidRouter::new(
        local_worker.clone(),
        registry.clone(),
        policy.clone(),
        node_identity.clone(),
        discovery.clone(),
    )
    .with_remote_access(Some(consumer.clone()), cli.allow_open_peers)
    .with_public_config(node_config_store.clone())
    .with_public_transport(public_transport.clone())
    .with_canary_qualifier(canary_qualifier)
    .with_local_rpc_offload(local_worker_uses_rpc_offload)
    .with_resident_models(resident_models.clone())
    .with_evidence_runtime(evidence)
    .with_redundant_verification(redundant_config);
    let router = match &cluster_quorum {
        Some(quorum) => router.with_cluster_quorum(quorum.clone()),
        None => router,
    };
    // The monitor reads aggregate queue counters through the router.
    let router = Arc::new(match slot_queue.clone() {
        Some(queue) => router.with_slot_queue(queue),
        None => router,
    });

    // Trusted-circle manifests use the primary identity. Public routes select
    // their separate transport identity through the router; in both cases the
    // manifest signer must match the authenticated delivering PeerId.
    let serve_model_content =
        !tor_socks5_active && (cli.serve_model_content || node_cfg.serve_model_content);
    let client_identity = node_identity.clone();
    // Fit gate for every path that can activate an installed GGUF (startup
    // catalog restore and runtime pulls). A model this computer cannot run is
    // installed and listed but never advertised as loaded.
    //
    // The hardware probe runs in the deferred startup task after the API is
    // bound. Until it finishes this slot stays empty and the gate rejects
    // every GGUF, so nothing can be activated before the fit check exists.
    let gguf_hardware: Option<
        Arc<std::sync::RwLock<Option<lucidd::runtime_manager::HardwareCapability>>>,
    > = startup_probe_task
        .as_ref()
        .map(|_| Arc::new(std::sync::RwLock::new(None)));
    let local_gguf_offer = gguf_hardware.as_ref().map(|slot| {
        let slot = slot.clone();
        let cfg = node_cfg.clone();
        lucidd::content::LocalGgufOfferGate::new(move |size_bytes| {
            let guard = slot
                .read()
                .map_err(|_| "the local-model fit check is unavailable".to_string())?;
            let Some(hardware) = guard.as_ref() else {
                return Err("the local-model fit check is still running".to_string());
            };
            let offer = lucidd::ollama::local_model_offer(hardware, &cfg, size_bytes);
            if offer.offer {
                Ok(())
            } else {
                Err(offer
                    .reason
                    .unwrap_or_else(|| "it does not fit this computer".to_string()))
            }
        })
    });
    let content_plane = match content_storage.as_ref() {
        Some((verified_model_dir, artifact_store)) => Some(Arc::new(ContentPlane::new(
            discovery.clone(),
            registry.clone(),
            artifact_store.clone(),
            verified_model_dir.clone(),
            ContentPlaneConfig {
                publish_provider: serve_model_content,
                local_gguf_activation: (worker_choice == Some(WorkerChoice::LlamaCpp)).then(|| {
                    LocalGgufActivation {
                        context_length: cli.llama_ctx_size as u32,
                        max_concurrent: 1,
                        backend: "llama.cpp".to_string(),
                    }
                }),
                local_gguf_offer,
                ..ContentPlaneConfig::default()
            },
        )?)),
        None => None,
    };
    if serve_model_content {
        let plane = content_plane
            .as_ref()
            .ok_or("--serve-model-content requires a configured content store")?;
        // Even an explicitly opted-in content server is circle-only. A
        // public inference registration never grants model/blob access.
        let handler = plane.blob_stream_handler();
        let circle = consumer.clone();
        let content_policy = policy.clone();
        let local_peer = *discovery.local_peer_id();
        let authorized_handler: phase_net::BlobStreamHandler =
            Arc::new(move |peer, request, frames| {
                let authorized = peer == local_peer
                    || circle
                        .authorized_circle_peers(&content_policy)
                        .contains(&peer);
                let handler = handler.clone();
                Box::pin(async move {
                    if authorized {
                        handler(peer, request, frames).await;
                    } else {
                        let _ = frames
                            .send(phase_net::BlobStreamFrame {
                                schema_version: phase_net::BLOB_STREAM_SCHEMA_VERSION,
                                content_id: request.content_id,
                                kind: phase_net::BlobStreamFrameKind::Rejected {
                                    reason: "content unavailable".to_string(),
                                },
                            })
                            .await;
                    }
                })
            });
        discovery.set_blob_stream_handler(Some(authorized_handler))?;
        tracing::info!("verified model-content serving enabled");
    }

    let cached_probe = Arc::new(tokio::sync::RwLock::new(None));
    {
        let probe_cache = cached_probe.clone();
        let probe_store = node_config_store.clone();
        tokio::spawn(async move {
            let cfg = probe_store.snapshot();
            let result = lucidd::runtime_manager::probe_system(&cfg).await;
            *probe_cache.write().await = Some(result);
        });
    }

    // Helper side of slice quorums: nodes that serve shard-rpc tunnels answer
    // enrolled coordinators' capacity-offer requests point-to-point. Nodes
    // that cannot serve tunnels install no responder, so requests to them
    // are dropped unread.
    let offer_serving: Option<Arc<dyn Fn() -> bool + Send + Sync>> =
        match (cli.shard_rpc_bridge_port, managed_shard_rpc.as_ref()) {
            // The operator runs the RPC server behind the bridge port.
            (Some(_), _) => Some(Arc::new(|| true)),
            (None, Some(provider)) => {
                let serving = provider.serving_watch();
                Some(Arc::new(move || serving.borrow().is_some()))
            }
            (None, None) => None,
        };
    let mut text_capacity_handler = None;
    if let Some(serving) = offer_serving {
        let source = lucidd::shard_worker::CapacityOfferSource {
            capacity: probed_capacity(cached_probe.clone()),
            serving,
            higher_priority_idle: Arc::new({
                let queue = slot_queue.clone();
                let workload = rpc_workload_gate.clone();
                move || {
                    queue
                        .as_ref()
                        .is_some_and(|queue| workload.public_cluster_idle(queue))
                }
            }),
            rpc_runtime_sha256: managed_rpc_sha256.clone(),
            device_metadata: probed_device_metadata(cached_probe.clone()),
        };
        text_capacity_handler = Some(lucidd::shard_worker::make_capacity_offer_handler(
            node_identity.clone(),
            policy.clone(),
            node_config_store.clone(),
            source,
        ));
        let hydration_engine = Arc::new(lucidd::shard_worker::ShardHydrationEngine::new(
            *discovery.local_peer_id(),
            lucidd::shard_worker::default_slice_cache_dir(),
            lucidd::shard_worker::default_rpc_hash_cache_dir(),
            content_storage.as_ref().map(|(v, _)| v.clone()),
            tor_socks5_active,
        ));
        discovery.set_shard_hydrate_handler(Some(
            lucidd::shard_worker::make_shard_hydrate_handler(
                policy.clone(),
                node_config_store.clone(),
                hydration_engine,
            ),
        ))?;
    }

    // Coordinator side of slice quorums: poll the helpers and plan every
    // local model.
    if let (Some(quorum), Some((verified_dir, _))) =
        (cluster_quorum.clone(), content_storage.as_ref())
    {
        tracing::info!(
            helpers = quorum.settings().helpers.len(),
            "automatic trusted-circle slice planning is active"
        );
        let candidate_consumer = consumer.clone();
        let candidate_policy = policy.clone();
        lucidd::cluster::quorum::QuorumEngine::new(
            quorum,
            discovery.clone(),
            Arc::new(lucidd::cluster::quorum::RegistryModels::new(
                registry.clone(),
                verified_dir.clone(),
            )),
            probed_capacity(cached_probe.clone()),
            node_config_store.clone(),
            managed_rpc_sha256.clone(),
        )
        .with_candidate_peers(Arc::new(move || {
            candidate_consumer
                .authorized_circle_peers(&candidate_policy)
                .into_iter()
                .collect()
        }))
        .spawn();
    }

    let (verified_model_dir, artifact_store) = match content_storage {
        Some((verified, store)) => (Some(verified), Some(store)),
        None => (None, None),
    };
    let content_plane_for_hydration = content_plane.clone();
    let image_engine = if image_execution_enabled {
        slot_queue.map(|queue| {
            Arc::new(lucidd::image_engine::ImageEngine::new(
                identity_path
                    .parent()
                    .unwrap_or_else(|| std::path::Path::new("."))
                    .to_path_buf(),
                node_identity.clone(),
                queue,
                policy.clone(),
                node_config_store.clone(),
                model_activator.clone(),
                lucidd::image_engine::ClusterContext {
                    discovery: discovery.clone(),
                    capacity: probed_capacity(cached_probe.clone()),
                    workload_gate: rpc_workload_gate.clone(),
                },
            ))
        })
    } else {
        None
    };
    if let Some(engine) = &image_engine {
        engine.install_cluster_handlers(text_capacity_handler)?;
    } else if let Some(handler) = text_capacity_handler {
        discovery.set_capacity_offer_handler(Some(handler))?;
    }
    if !tor_socks5_active
        && !cli.no_local_worker
        && matches!(cli.mode, NodeMode::Auto | NodeMode::Worker)
    {
        if let Some(queue) = router.slot_queue().cloned() {
            let handler = lucidd::router::make_capability_relay_handler(
                inference_stream_handler.take(),
                consumer.bridge_registry().clone(),
                image_engine.clone(),
                queue,
                node_identity.clone(),
                policy.clone(),
                node_config_store.clone(),
            );
            discovery.set_job_relay_stream_handler(Some(handler.clone()))?;
            inference_stream_handler = Some(handler);
        }
    }
    let state = AppState {
        router,
        client_identity,
        registry: registry.clone(),
        model_dir: source_model_dir,
        artifact_store,
        verified_model_dir,
        content_plane,
        consumer,
        discovery,
        policy: policy.clone(),
        node_config: node_config_store.clone(),
        cached_probe,
        runtime_lock: Arc::new(tokio::sync::Mutex::new(())),
        started_at: tokio::time::Instant::now(),
        shard_stage_bridge_port: cli.shard_stage_bridge_port,
        tor_socks5_proxy: tor_socks5_cfg
            .as_ref()
            .map(|cfg| cfg.proxy_addr.to_string()),
    };
    let resident_models_for_ps = resident_models.clone();
    let registry_for_ps = registry.clone();
    let resident_models_provider: ResidentModelsProvider = Arc::new(move || {
        let resident_models = resident_models_for_ps.clone();
        let registry = registry_for_ps.clone();
        Box::pin(async move {
            let local_caps = registry.local_models_async().await;
            resident_models
                .snapshot()
                .into_iter()
                .map(|info| {
                    let matched = local_caps.iter().find(|caps| {
                        caps.model_cid.to_hex() == info.model_id || caps.model_id == info.model_id
                    });
                    let name = matched
                        .map(|caps| caps.model_id.clone())
                        .unwrap_or_else(|| info.model_id.clone());
                    let digest = matched.map(|caps| caps.model_cid.to_hex()).or_else(|| {
                        lucidd::ModelCid::from_hex(&info.model_id)
                            .ok()
                            .map(|cid| cid.to_hex())
                    });
                    ResidentModel {
                        name: name.clone(),
                        model: name,
                        digest,
                        size: None,
                        size_vram: None,
                        expires_at: None,
                    }
                })
                .collect()
        })
    });
    let wasm_engine = match &local_wasm_paths {
        Some((config_path, artifacts_dir)) if !tor_socks5_active => {
            let loaded = lucidd::wasm_engine::WasmEngine::from_operator_paths(
                config_path,
                artifacts_dir,
                node_identity.clone(),
                policy.clone(),
            )?
            .map(Arc::new);
            if let Some(engine) = &loaded {
                let status = engine.status();
                tracing::info!(
                    approved_modules = status.approved_module_cids.len(),
                    max_concurrent_jobs = status.max_concurrent_jobs,
                    "local-only PLASM numerical compute enabled on authenticated loopback API"
                );
            } else {
                tracing::info!(
                    "local-only PLASM config loaded with provide_wasm_enabled=false; staying disabled"
                );
            }
            loaded
        }
        _ => None,
    };
    // Remote WASM serving only with the operator's explicit `share_wasm`
    // consent, never in Tor mode; other workloads keep their handler.
    if let Some(engine) = wasm_engine.as_ref().filter(|_| !tor_socks5_active) {
        if let Some(handler) = engine.trusted_circle_relay_handler(inference_stream_handler) {
            circle_discovery.set_job_relay_stream_handler(Some(handler))?;
            engine.spawn_trusted_circle_config_watcher();
            tracing::info!(
                circle_submitters = engine.status().trusted_circle.circle_submitters,
                "Trusted Circle PLASM sharing enabled for explicitly enrolled peers"
            );
        }
    }

    let app = state.router_with_monitor_and_wasm(
        addr.ip().to_canonical().is_loopback(),
        resident_models_provider,
        rpc_traffic_tracker,
        Some(monitor_telemetry),
        model_activator,
        image_engine,
        wasm_engine,
    );

    let ac_sleep_guard =
        lucidd::policy::AcSleepGuard::start(policy.clone(), node_config_store.clone());

    let registry_for_hydration = registry.clone();
    let llama_ctx_size_for_hydration = cli.llama_ctx_size as u32;

    tracing::info!(
        %addr,
        resident_models = resident_models.snapshot().len(),
        "lucidd listening"
    );
    let listener = tokio::net::TcpListener::bind(addr).await?;
    let bound_http_port = listener.local_addr()?.port();
    let web_gateway = if let Some(gw_addr) = cli.web_gateway_listen {
        let gw_listener = tokio::net::TcpListener::bind(gw_addr).await?;
        let backend = Arc::new(
            lucidd::web_gateway::LoopbackGatewayBackend::new(bound_http_port)
                .map_err(|e| format!("failed to initialize web gateway backend: {e}"))?,
        );
        let gw_config = lucidd::web_gateway::WebGatewayConfig {
            trusted_proxy: cli.web_gateway_trusted_proxy,
            ..Default::default()
        };
        let gw_request_timeout = gw_config.request_timeout;
        let gw_state = lucidd::web_gateway::WebGatewayState::new(backend, gw_config)
            .map_err(|e| format!("failed to initialize web gateway state: {e}"))?;
        let gw_router = lucidd::web_gateway::build_web_gateway_router(gw_state);
        tracing::info!(
            listen = %gw_listener.local_addr()?,
            "stateless public-pool web chat gateway listening"
        );
        Some((gw_listener, gw_router, gw_request_timeout))
    } else {
        None
    };

    // Run local model verification and installed-catalog restoration right
    // after the HTTP socket is open so desktop and CLI clients connect
    // immediately while cryptographic GGUF verification completes cleanly.
    if deferred_llama_hydration.is_some() || content_plane_for_hydration.is_some() {
        let node_config_for_hydration = node_config_store.clone();
        tokio::spawn(async move {
            if let Some(DeferredLlamaHydration {
                model_dir,
                verified_model_dir,
                artifact_store,
                scan_dirs,
                approved_sources,
            }) = deferred_llama_hydration
            {
                // Probe the hardware before importing so a model this computer
                // cannot run is imported and listed but never advertised.
                let hydration_cfg = node_config_for_hydration.snapshot();
                let probe = match startup_probe_task {
                    Some(task) => match task.await {
                        Ok(probe) => probe,
                        Err(error) => {
                            tracing::warn!(
                                %error,
                                "startup hardware probe task failed; probing inline for the local-model fit gate"
                            );
                            lucidd::runtime_manager::probe_system(&hydration_cfg).await
                        }
                    },
                    None => lucidd::runtime_manager::probe_system(&hydration_cfg).await,
                };
                // Install the fit gate before the catalog restore below so a
                // restored GGUF cannot be activated before the probe exists.
                if let Some(slot) = &gguf_hardware {
                    match slot.write() {
                        Ok(mut guard) => *guard = Some(probe.hardware.clone()),
                        Err(_) => tracing::warn!(
                            "local-model fit gate lock was poisoned; GGUF activation stays withheld"
                        ),
                    }
                }
                let mut advertised = 0usize;
                let mut not_offered = 0usize;
                for dir in &scan_dirs {
                    let Ok(entries) = std::fs::read_dir(dir) else {
                        tracing::warn!(dir = %dir.display(), "cannot read model directory during startup hydration");
                        continue;
                    };
                    for entry in entries.flatten() {
                        let path = entry.path();
                        if path.extension().and_then(|s| s.to_str()) != Some("gguf") {
                            continue;
                        }
                        let Some(model_id) =
                            path.file_stem().and_then(|s| s.to_str()).map(str::to_owned)
                        else {
                            continue;
                        };
                        if lucidd::runtime_manager::is_mmproj_filename(&model_id) {
                            continue;
                        }
                        let size_bytes = std::fs::metadata(&path).map(|m| m.len()).unwrap_or(0);
                        let offer = lucidd::ollama::local_model_offer(
                            &probe.hardware,
                            &hydration_cfg,
                            size_bytes,
                        );
                        match registry_for_hydration
                            .import_verified_gguf(
                                artifact_store.clone(),
                                dir.clone(),
                                path,
                                verified_model_dir.clone(),
                                &model_id,
                                llama_ctx_size_for_hydration,
                                1,
                                "llama.cpp",
                                offer.offer,
                            )
                            .await
                        {
                            Ok(caps) => {
                                if offer.offer {
                                    advertised += 1;
                                    tracing::info!(
                                        model = %model_id,
                                        cid = %caps.model_cid.to_hex(),
                                        dht_published = registry_for_hydration.dht_publish_enabled(),
                                        "verified and registered local model"
                                    );
                                } else {
                                    not_offered += 1;
                                    tracing::info!(
                                        model = %model_id,
                                        "local model not offered: {model_id} does not fit this computer"
                                    );
                                    if let Some(reason) = offer.reason {
                                        registry_for_hydration
                                            .mark_model_unoffered(&model_id, reason)
                                            .await;
                                    }
                                }
                            }
                            Err(error) => {
                                tracing::warn!(
                                    model = %model_id,
                                    error = %error,
                                    "failed to verify/import local model"
                                );
                            }
                        }
                    }
                }
                for approved in &approved_sources {
                    // Serialize hydration with live settings mutations/removals so
                    // removing a starter model during startup never races publication.
                    let _mutations = node_config_for_hydration.lock_mutations().await;
                    let still_approved = node_config_for_hydration
                        .snapshot()
                        .approved_model_sources
                        .iter()
                        .any(|cur| {
                            cur.name == approved.name
                                && cur.path == approved.path
                                && cur.source == approved.source
                        });
                    if !still_approved {
                        tracing::info!(
                            model = %approved.name,
                            "skipping startup hydration for model removed from node settings"
                        );
                        continue;
                    }
                    let approved_check = approved.clone();
                    match tokio::task::spawn_blocking(move || {
                        lucidd::starter_models::verify_approved_starter_source(&approved_check)
                    })
                    .await
                    {
                        Ok(Ok(())) => {}
                        Ok(Err(error)) => {
                            tracing::warn!(
                                model = %approved.name,
                                error = %error,
                                "starter model failed pinned SHA-256 verification during startup hydration; skipping"
                            );
                            continue;
                        }
                        Err(error) => {
                            tracing::warn!(
                                model = %approved.name,
                                error = %error,
                                "starter model startup verification task failed; skipping"
                            );
                            continue;
                        }
                    }
                    let Some(parent) = approved.path.parent().map(PathBuf::from) else {
                        continue;
                    };
                    let size_bytes = std::fs::metadata(&approved.path)
                        .map(|m| m.len())
                        .unwrap_or(0);
                    let offer = lucidd::ollama::local_model_offer(
                        &probe.hardware,
                        &hydration_cfg,
                        size_bytes,
                    );
                    match registry_for_hydration
                        .import_verified_gguf_file(
                            artifact_store.clone(),
                            parent,
                            approved.path.clone(),
                            approved.mmproj_path.clone(),
                            verified_model_dir.clone(),
                            &approved.name,
                            llama_ctx_size_for_hydration,
                            1,
                            "llama.cpp",
                            offer.offer,
                        )
                        .await
                    {
                        Ok(caps) => {
                            if !offer.offer {
                                not_offered += 1;
                                tracing::info!(
                                    model = %approved.name,
                                    "local model not offered: {} does not fit this computer",
                                    approved.name
                                );
                                if let Some(reason) = offer.reason {
                                    registry_for_hydration
                                        .mark_model_unoffered(&approved.name, reason)
                                        .await;
                                }
                                continue;
                            }
                            if approved.source == lucidd::starter_models::STARTER_SOURCE {
                                let expected = lucidd::starter_models::expected_starter_cid_hex(
                                    &approved.name,
                                );
                                if expected.is_none_or(|pin| {
                                    !caps.model_cid.to_hex().eq_ignore_ascii_case(pin)
                                }) {
                                    let _ = registry_for_hydration.withdraw(&caps.model_cid).await;
                                    let _ = registry_for_hydration
                                        .withdraw_installed_content(&approved.name)
                                        .await;
                                    tracing::warn!(
                                        model = %approved.name,
                                        "withdrew starter model after post-import pinned CID mismatch"
                                    );
                                    continue;
                                }
                            }
                            advertised += 1;
                            tracing::info!(
                                model = %approved.name,
                                source = %approved.source,
                                cid = %caps.model_cid.to_hex(),
                                "verified and advertised approved local/Ollama model"
                            );
                        }
                        Err(error) => {
                            tracing::warn!(
                                model = %approved.name,
                                error = %error,
                                "failed to verify/import approved local/Ollama model"
                            );
                        }
                    }
                }
                tracing::info!(
                    count = advertised,
                    not_offered = not_offered,
                    source_dir = ?model_dir,
                    verified_dir = ?verified_model_dir,
                    "verified local models"
                );
            }

            if let Some(plane) = content_plane_for_hydration.as_ref() {
                match plane.restore_installed_catalog().await {
                    Ok(restored) => {
                        if let Err(error) = plane.persist_installed_catalog().await {
                            tracing::warn!(%error, "failed to persist restored content catalog");
                        }
                        if !restored.is_empty() {
                            tracing::info!(
                                count = restored.len(),
                                "restored independently verified installed-content catalog"
                            );
                        }
                    }
                    Err(error) => {
                        tracing::warn!(%error, "failed to restore installed-content catalog during startup hydration");
                    }
                }
            }

            if serve_model_content {
                for installed in registry_for_hydration.local_installed_async().await {
                    if let Err(error) = registry_for_hydration
                        .publish_installed_content_provider(&installed.model_cid)
                        .await
                    {
                        tracing::warn!(
                            cid = %installed.model_cid.to_hex(),
                            %error,
                            "failed to publish installed content provider"
                        );
                    }
                }
            }
        });
    }

    let exit_on_stdin_eof = cli.exit_on_stdin_eof;
    let (shutdown_tx, mut shutdown_rx) = tokio::sync::watch::channel(false);
    let gw_task = web_gateway.map(|(gw_listener, gw_router, gw_request_timeout)| {
        let gw_shutdown = shutdown_rx.clone();
        tokio::spawn(async move {
            lucidd::web_gateway::serve_web_gateway(
                gw_listener,
                gw_router,
                gw_request_timeout,
                gw_shutdown,
            )
            .await;
        })
    });
    tokio::spawn(async move {
        shutdown_signal(exit_on_stdin_eof).await;
        let _ = shutdown_tx.send(true);
    });
    axum::serve(listener, app)
        .with_graceful_shutdown(async move {
            let _ = shutdown_rx.wait_for(|v| *v).await;
            if let Some(task) = _reachability_maintenance {
                task.abort();
                let _ = task.await;
            }
            public_transport.shutdown().await;
            ac_sleep_guard.shutdown().await;
            // Withdraw the trusted-circle bridge and kill and reap the
            // auto-managed ggml-rpc-server first, rather than after HTTP
            // clients drain (which has no deadline). If serving fails instead,
            // dropping the provider stops it, and the server's lifeline guard
            // kills it once lucidd exits.
            if let Some(managed) = managed_shard_rpc {
                managed.shutdown().await;
            }
        })
        .await?;
    if let Some(task) = gw_task {
        let _ = task.await;
    }
    tracing::info!("lucidd shutdown complete");
    Ok(())
}

async fn shutdown_signal(exit_on_stdin_eof: bool) {
    let ctrl_c = async {
        let _ = tokio::signal::ctrl_c().await;
    };
    let stdin_eof = async move {
        if !exit_on_stdin_eof {
            std::future::pending::<()>().await;
            return;
        }
        let (tx, rx) = tokio::sync::oneshot::channel::<()>();
        let spawn_res = std::thread::Builder::new()
            .name("stdin-lifeline".to_string())
            .spawn(move || {
                use std::io::Read;
                let mut stdin = std::io::stdin().lock();
                let mut buf = [0u8; 64];
                loop {
                    match stdin.read(&mut buf) {
                        Ok(0) | Err(_) => {
                            let _ = tx.send(());
                            break;
                        }
                        Ok(_) => {}
                    }
                }
            });
        if spawn_res.is_ok() {
            let _ = rx.await;
            tracing::info!("parent stdin closed; shutting down lucidd cleanly");
        } else {
            std::future::pending::<()>().await;
        }
    };
    #[cfg(unix)]
    let terminate = async {
        if let Ok(mut sigterm) =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
        {
            sigterm.recv().await;
        } else {
            std::future::pending::<()>().await;
        }
    };
    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();

    tokio::select! {
        () = ctrl_c => {
            tracing::info!("received SIGINT; shutting down lucidd cleanly");
        }
        () = terminate => {
            tracing::info!("received SIGTERM; shutting down lucidd cleanly");
        }
        () = stdin_eof => {}
    }
}

async fn run_cli_subcommand(
    command: Command,
    identity_path: Option<PathBuf>,
    control_token_file: Option<PathBuf>,
    node_config_path: Option<PathBuf>,
) -> Result<(), Box<dyn std::error::Error>> {
    match command {
        Command::InitIdentity => {
            let path = match identity_path {
                Some(p) => p,
                None => default_identity_path()
                    .map_err(|e| format!("could not resolve default identity path: {e}"))?,
            };
            let existed = path.is_file();
            let identity = NodeIdentity::load_or_create(&path)
                .map_err(|e| format!("identity load_or_create({path:?}): {e}"))?;
            let peer_id = lucidd::registry::peer_id_from_ed25519_pubkey(&identity.peer_id_bytes())
                .map_err(|e| format!("derive peer id: {e}"))?;
            println!(
                "Identity {} : {}",
                if existed { "verified" } else { "created " },
                path.display()
            );
            println!("PeerId            : {peer_id}");
            Ok(())
        }
        Command::Pi(args) => Ok(agent_launcher::run(agent_launcher::Agent::Pi, args).await?),
        Command::Opencode(args) => {
            Ok(agent_launcher::run(agent_launcher::Agent::OpenCode, args).await?)
        }
        Command::Claude(args) => {
            Ok(agent_launcher::run(agent_launcher::Agent::Claude, args).await?)
        }
        Command::Probe => {
            let store = lucidd::node_config::NodeConfigStore::load_or_default(node_config_path)?;
            let probe = lucidd::runtime_manager::probe_system(&store.snapshot()).await;
            println!("Hardware: {}", probe.hardware.summary);
            println!(
                "Existing Ollama: {}",
                if let Some(ver) = &probe.existing_inference.ollama_version {
                    format!("running (v{ver})")
                } else if probe.existing_inference.ollama_store_found {
                    "installed (local models found)".to_string()
                } else {
                    "not detected".to_string()
                }
            );
            println!(
                "Inference Runtime: {} ({})",
                probe.runtime.status,
                probe
                    .runtime
                    .pinned_path
                    .as_deref()
                    .or(probe.runtime.detected_path.as_deref())
                    .unwrap_or("none pinned yet")
            );
            if probe.discovered_models.is_empty() {
                println!("Discovered local GGUF models: none");
            } else {
                println!("Discovered local GGUF models (read-only, permission required to share):");
                for m in &probe.discovered_models {
                    let gb = (m.size_bytes as f64) / (1024.0 * 1024.0 * 1024.0);
                    println!(
                        "  - {} ({:.2} GB, source={}, fits={})",
                        m.name, gb, m.source, m.fits_hardware
                    );
                }
            }
            Ok(())
        }
        Command::Models { api } => {
            let token = load_local_control_token(identity_path, control_token_file)?;
            let body: serde_json::Value =
                local_control_get(&api, "/api/lucid/models", &token).await?;
            let models = body
                .get("models")
                .and_then(|v| v.as_array())
                .cloned()
                .unwrap_or_default();
            if models.is_empty() {
                println!("No models available yet. Add a model folder or join a network.");
                return Ok(());
            }
            println!(
                "{:<32} {:<10} {:<8} {:<10}",
                "MODEL", "SOURCE", "PEERS", "PROVIDING"
            );
            for m in models {
                let name = m.get("name").and_then(|v| v.as_str()).unwrap_or("-");
                let source = m.get("source").and_then(|v| v.as_str()).unwrap_or("-");
                let peers = m.get("peer_count").and_then(|v| v.as_u64()).unwrap_or(0);
                let providing = m
                    .get("providing")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false);
                println!(
                    "{:<32} {:<10} {:<8} {:<10}",
                    name,
                    source,
                    peers,
                    if providing { "yes" } else { "no" }
                );
            }
            Ok(())
        }
        Command::Peers { api } => {
            let token = load_local_control_token(identity_path, control_token_file)?;
            let body: serde_json::Value =
                local_control_get(&api, "/api/lucid/peers", &token).await?;
            let peers = body
                .get("peers")
                .and_then(|v| v.as_array())
                .cloned()
                .unwrap_or_default();
            let path = body
                .get("active_path")
                .and_then(|v| v.as_str())
                .unwrap_or("none");
            println!("Connected peers: {} (path: {})", peers.len(), path);
            for p in peers {
                println!(
                    "  - {} ({})",
                    p.get("peer_id").and_then(|v| v.as_str()).unwrap_or("-"),
                    p.get("path").and_then(|v| v.as_str()).unwrap_or("-")
                );
            }
            Ok(())
        }
        Command::Invite {
            api,
            ttl_seconds,
            code,
            mutual,
        } => {
            let token = load_local_control_token(identity_path, control_token_file)?;
            if code {
                let body = local_control_post(
                    &api,
                    "/api/lucid/pair/code/create",
                    &token,
                    serde_json::json!({ "mutual": mutual }),
                )
                .await?;
                let session: lucidd::pairing::PairSessionInfo = serde_json::from_value(body)?;
                let code = session
                    .code
                    .as_deref()
                    .ok_or("Spoken code is unavailable.")?;
                println!("{code}");
                let expiry = chrono::DateTime::from_timestamp(session.expires_at as i64, 0)
                    .ok_or("Invalid spoken code expiry.")?;
                eprintln!(
                    "Expires at {} UTC. Waiting for the other device…",
                    expiry.format("%Y-%m-%d %H:%M:%S")
                );
                return wait_for_pair(&api, &token, session).await;
            }
            let body: serde_json::Value = local_control_post(
                &api,
                "/api/lucid/invitations",
                &token,
                serde_json::json!({ "ttl_seconds": ttl_seconds, "mutual": mutual }),
            )
            .await?;
            if let Some(invite) = body.get("invitation").and_then(|v| v.as_str()) {
                println!("{invite}");
                Ok(())
            } else {
                Err(format!("unexpected response: {body}").into())
            }
        }
        Command::Join {
            invitation,
            api,
            one_way,
        } => {
            let token = load_local_control_token(identity_path, control_token_file)?;
            if let Ok(code) = lucidd::pairing::normalize_spoken_code(&invitation) {
                let body = local_control_post(
                    &api,
                    "/api/lucid/pair/code/join",
                    &token,
                    serde_json::json!({ "code": code, "accept_mutual": !one_way }),
                )
                .await?;
                return wait_for_pair(&api, &token, serde_json::from_value(body)?).await;
            }
            let body: serde_json::Value = local_control_post(
                &api,
                "/api/lucid/enroll",
                &token,
                serde_json::json!({ "invitation": invitation }),
            )
            .await?;
            println!("{}", serde_json::to_string_pretty(&body)?);
            Ok(())
        }
        Command::Bench {
            model,
            requests,
            concurrency,
            max_tokens,
            api,
            output,
        } => {
            let base = validate_loopback_api_base(&api)?;
            let report = lucidd::bench::run_benchmark(lucidd::bench::BenchConfig {
                api_base: base,
                model,
                total_requests: requests,
                concurrency,
                max_tokens,
                timeout_secs: 180,
            })
            .await?;
            println!(
                "Model: {} | Requests: {}/{} ok | Peer-verified receipts: {} | Local commitments: {} | Throughput: {:.2} jobs/s ({:.1} self-reported tok/s, {:.1} chunks/s)",
                report.model,
                report.succeeded,
                report.total_requests,
                report.receipt_verified_count,
                report.local_commitments,
                report.jobs_per_second,
                report.tokens_per_second,
                report.chunks_per_second
            );
            println!(
                "TTFT p50/p95: {:?} / {:?} ms | Duration p50/p95: {:?} / {:?} ms",
                report.ttft_p50_ms.map(|v| v.round()),
                report.ttft_p95_ms.map(|v| v.round()),
                report.duration_p50_ms.map(|v| v.round()),
                report.duration_p95_ms.map(|v| v.round()),
            );
            println!("Route distribution: {:?}", report.route_distribution);
            if let Some(out_path) = output {
                if let Some(parent) = out_path.parent() {
                    if !parent.as_os_str().is_empty() {
                        std::fs::create_dir_all(parent)?;
                    }
                }
                std::fs::write(&out_path, serde_json::to_string_pretty(&report)?)?;
                println!("Saved sanitized benchmark report: {}", out_path.display());
            }
            Ok(())
        }
        Command::Cluster { action } => {
            match action {
                ClusterCommand::Status { api } => {
                    let token = load_local_control_token(identity_path, control_token_file)?;
                    let body: serde_json::Value =
                        local_control_get(&api, "/api/lucid/cluster", &token).await?;
                    println!("{}", serde_json::to_string_pretty(&body)?);
                    Ok(())
                }
                ClusterCommand::Inspect { path } => {
                    let meta = lucidd::shard_plan::inspect_gguf_shard_metadata(&path)?;
                    let gb = (meta.file_size_bytes as f64) / (1024.0 * 1024.0 * 1024.0);
                    println!(
                        "GGUF: {} | arch={} | layers={} | embed_dim={:?} | size={:.2} GiB",
                        path.display(),
                        meta.architecture,
                        meta.block_count,
                        meta.embedding_length,
                        gb
                    );
                    Ok(())
                }
                ClusterCommand::Plan {
                    model,
                    gguf,
                    layers,
                    size_gib,
                    peers,
                } => {
                    let coordinator = match identity_path {
                        Some(p) => NodeIdentity::load_or_create(&p)?,
                        None => NodeIdentity::load_or_create(&default_identity_path()?)?,
                    };
                    let cid_hex = lucidd::ModelCid::development_name_hash(&model).to_hex();
                    let spec = if let Some(path) = gguf {
                        let meta = lucidd::shard_plan::inspect_gguf_shard_metadata(&path)?;
                        lucidd::shard_plan::shard_spec_from_gguf(cid_hex, model.clone(), &meta)
                    } else {
                        let meta = lucidd::shard_plan::GgufShardMetadata {
                            architecture: "llama".to_string(),
                            block_count: layers,
                            embedding_length: None,
                            file_size_bytes: size_gib.saturating_mul(1024 * 1024 * 1024),
                        };
                        lucidd::shard_plan::shard_spec_from_gguf(cid_hex, model.clone(), &meta)
                    };

                    let mut capacities = Vec::with_capacity(peers.len());
                    for raw in &peers {
                        let parts: Vec<&str> = raw.split(':').collect();
                        if parts.len() != 3 {
                            return Err(format!(
                                "invalid --peer '{raw}': expected NAME:GIB:BACKEND"
                            )
                            .into());
                        }
                        let gib: u64 = parts[1].parse()?;
                        let ephem = NodeIdentity::generate();
                        capacities.push(lucidd::shard_plan::PeerShardCapacity {
                            peer_id: parts[0].to_string(),
                            verifying_key_hex: hex::encode(ephem.peer_id_bytes()),
                            available_memory_bytes: gib.saturating_mul(1024 * 1024 * 1024),
                            backend: parts[2].to_string(),
                        });
                    }

                    let now_ms = SystemTime::now()
                        .duration_since(UNIX_EPOCH)
                        .unwrap_or_default()
                        .as_millis() as u64;
                    let signed = lucidd::shard_plan::plan_pipeline_shards(
                        &coordinator,
                        &spec,
                        &capacities,
                        lucidd::shard_plan::ShardTrustTier::TrustedCircle,
                        now_ms,
                        30 * 60 * 1000,
                    )?;
                    lucidd::shard_plan::verify_shard_plan(&signed, now_ms)?;
                    println!(
                        "Signed Plan: {} | Model: {} ({} layers) | Trust: {}",
                        signed.plan.plan_id,
                        signed.plan.model_alias,
                        signed.plan.total_layers,
                        signed.plan.trust_label
                    );
                    for st in &signed.plan.stages {
                        let est_gib =
                            (st.estimated_memory_bytes as f64) / (1024.0 * 1024.0 * 1024.0);
                        println!(
                        "  Stage {} -> {:<20} layers {:>2}..{:<2} ({:>2} layers, ~{:.2} GiB){}{}",
                        st.stage_index,
                        st.peer_id,
                        st.start_layer,
                        st.end_layer,
                        st.end_layer - st.start_layer,
                        est_gib,
                        if st.includes_embedding { " [embed]" } else { "" },
                        if st.includes_lm_head { " [lm_head]" } else { "" }
                    );
                    }
                    println!(
                        "Coordinator Sig: {}… (verified)",
                        &signed.coordinator_signature_hex[..24]
                    );
                    Ok(())
                }
            }
        }
        Command::Update {
            check,
            tag,
            repo,
            yes,
            prerelease,
            json,
        } => {
            let status =
                lucidd::updater::check_for_update_with_channel(&repo, tag.as_deref(), prerelease)
                    .await?;
            if check || !yes {
                if json {
                    println!("{}", serde_json::to_string_pretty(&status)?);
                } else {
                    println!("Current version : v{}", status.current_version);
                    println!(
                        "Latest release  : {}{}",
                        status.latest_tag,
                        if status.prerelease {
                            " (prerelease)"
                        } else {
                            ""
                        }
                    );
                    println!("Target          : {}", status.target);
                    if let Some(asset) = &status.asset_name {
                        println!("Verified asset  : {asset}");
                    }
                    println!("Release notes   : {}", status.release_url);
                    if !check {
                        if status.update_available || tag.is_some() {
                            println!(
                                "\nRe-run with `--yes` to download, verify SHA-256, and replace this binary."
                            );
                        } else {
                            println!("\nAlready up to date.");
                        }
                    }
                }
                return Ok(());
            }

            if tag.is_none() && !status.update_available {
                if json {
                    println!("{}", serde_json::to_string_pretty(&status)?);
                } else {
                    println!(
                        "Already up to date (v{}, latest {}). Pass `--tag {}` to reinstall explicitly.",
                        status.current_version, status.latest_tag, status.latest_tag
                    );
                }
                return Ok(());
            }

            let target_tag = tag.as_deref().unwrap_or(status.latest_tag.as_str());
            let installed =
                lucidd::updater::install_cli_update(&repo, Some(target_tag), None).await?;
            if json {
                println!("{}", serde_json::to_string_pretty(&installed)?);
            } else {
                println!("Updated to {}", installed.tag);
                println!("Asset   : {}", installed.asset_name);
                println!("SHA-256 : {}", installed.sha256);
                println!("Binary  : {}", installed.installed_path.display());
                println!("Restart any running lucidd daemon to activate the new version.");
            }
            Ok(())
        }
    }
}

fn validate_loopback_api_base(raw: &str) -> Result<String, Box<dyn std::error::Error>> {
    let trimmed = raw.trim().trim_end_matches('/');
    let parsed = reqwest::Url::parse(trimmed)?;
    if parsed.scheme() != "http" {
        return Err("local control API must use http:// on loopback".into());
    }
    match parsed.host_str() {
        Some("127.0.0.1" | "localhost" | "::1" | "[::1]") => Ok(trimmed.to_string()),
        _ => Err("refusing to send control token to non-loopback host".into()),
    }
}

fn load_local_control_token(
    identity_path: Option<PathBuf>,
    control_token_file: Option<PathBuf>,
) -> Result<String, Box<dyn std::error::Error>> {
    let token_path = match control_token_file {
        Some(p) => p,
        None => {
            let id = match identity_path {
                Some(p) => p,
                None => default_identity_path()?,
            };
            identity_sidecar_path(&id, ".control-token")
        }
    };
    let token = std::fs::read_to_string(&token_path)
        .map_err(|e| {
            format!(
                "could not read local control token {}: {e}",
                token_path.display()
            )
        })?
        .trim()
        .to_string();
    if token.is_empty() {
        return Err("local control token file is empty".into());
    }
    Ok(token)
}

async fn wait_for_pair(
    api: &str,
    token: &str,
    mut session: lucidd::pairing::PairSessionInfo,
) -> Result<(), Box<dyn std::error::Error>> {
    use lucidd::pairing::{PairSessionInfo, PairState};

    let stop = tokio::signal::ctrl_c();
    tokio::pin!(stop);
    while !session.state.is_terminal() {
        tokio::select! {
            result = &mut stop => {
                result?;
                local_control_post(api, "/api/lucid/pair/cancel", token,
                    serde_json::json!({ "session_id": session.session_id })).await?;
                return Err("Pairing cancelled.".into());
            }
            result = async {
                tokio::time::sleep(std::time::Duration::from_secs(1)).await;
                local_control_get(api, "/api/lucid/pair/pending", token).await
            } => {
                let mut body = result?;
                let sessions: Vec<PairSessionInfo> = serde_json::from_value(body["sessions"].take())?;
                session = sessions.into_iter()
                    .find(|candidate| candidate.session_id == session.session_id)
                    .ok_or("The pairing session is no longer available.")?;
            }
        }
    }
    if session.state != PairState::Completed {
        return Err(session.message.into());
    }
    let direction = if session.mutual_granted == Some(true) {
        "mutual access"
    } else {
        "one-way access"
    };
    println!("Pairing complete ({direction}).");
    Ok(())
}

async fn local_control_get(
    api_base: &str,
    path: &str,
    token: &str,
) -> Result<serde_json::Value, Box<dyn std::error::Error>> {
    let base = validate_loopback_api_base(api_base)?;
    let client = reqwest::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(std::time::Duration::from_secs(10))
        .build()?;
    let resp = client
        .get(format!("{base}{path}"))
        .bearer_auth(token)
        .send()
        .await?;
    let status = resp.status();
    let body: serde_json::Value = resp.json().await?;
    if !status.is_success() {
        return Err(format!("HTTP {status}: {body}").into());
    }
    Ok(body)
}

async fn local_control_post(
    api_base: &str,
    path: &str,
    token: &str,
    payload: serde_json::Value,
) -> Result<serde_json::Value, Box<dyn std::error::Error>> {
    let base = validate_loopback_api_base(api_base)?;
    let client = reqwest::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(std::time::Duration::from_secs(30))
        .build()?;
    let resp = client
        .post(format!("{base}{path}"))
        .bearer_auth(token)
        .json(&payload)
        .send()
        .await?;
    let status = resp.status();
    let body: serde_json::Value = resp.json().await?;
    if !status.is_success() {
        return Err(format!("HTTP {status}: {body}").into());
    }
    Ok(body)
}

fn validate_http_bind_addr(addr: SocketAddr) -> Result<(), String> {
    if !addr.ip().is_loopback() {
        return Err(format!(
            "refusing unauthenticated LUCID HTTP bind on non-loopback address {addr}; \
             bind lucidd to 127.0.0.1/::1 and expose it only through an authenticating proxy"
        ));
    }
    Ok(())
}

/// Folders and admin-approved model files the startup import must cover.
///
/// `--model-dir` replaces the folder scan (the admin pointed at one folder;
/// don't crawl every `node.toml` `model_dir`, which can hold 100+ GB of
/// models the admin did not approve). The explicit per-model
/// `approved_model_sources` list is always imported: an approval from the
/// "Model folder" provide path names one file, not a folder scan.
fn startup_import_sources(
    cli_model_dir: Option<&std::path::Path>,
    node_cfg: &lucidd::node_config::NodeConfig,
) -> (Vec<PathBuf>, Vec<lucidd::node_config::ApprovedModelSource>) {
    let mut scan_dirs = Vec::new();
    if let Some(cli_dir) = cli_model_dir {
        scan_dirs.push(cli_dir.to_path_buf());
    } else {
        scan_dirs.extend(node_cfg.model_dirs.iter().cloned());
    }
    (scan_dirs, node_cfg.approved_model_sources.clone())
}

/// Backfill `approved_model_sources` for legacy `node.toml` files that stored
/// `approved_provide_models` before per-model source paths were persisted.
/// Matches exact names or `:latest`-normalized names against read-only disk
/// discovery and returns how many sources were added.
fn backfill_legacy_approved_sources(
    cfg: &mut lucidd::node_config::NodeConfig,
    discovered: &[lucidd::runtime_manager::DiscoveredLocalModel],
) -> usize {
    let mut added = 0usize;
    for approved_name in &cfg.approved_provide_models {
        let approved_norm = approved_name
            .strip_suffix(":latest")
            .unwrap_or(approved_name);
        let found = discovered.iter().find(|m| {
            m.name == *approved_name
                || m.name.strip_suffix(":latest").unwrap_or(&m.name) == approved_norm
        });
        let discovered_mmproj = found
            .and_then(|m| m.mmproj_path.as_deref())
            .map(PathBuf::from)
            .filter(|p| p.is_absolute());
        if let Some(existing) = cfg
            .approved_model_sources
            .iter_mut()
            .find(|s| s.name == *approved_name)
        {
            if existing.mmproj_path.is_none() && discovered_mmproj.is_some() {
                existing.mmproj_path = discovered_mmproj;
                added += 1;
            }
            continue;
        }
        if let Some(found) = found {
            let path = PathBuf::from(&found.path);
            if path.is_absolute() {
                cfg.approved_model_sources
                    .push(lucidd::node_config::ApprovedModelSource {
                        name: approved_name.clone(),
                        path,
                        source: found.source.clone(),
                        mmproj_path: discovered_mmproj,
                    });
                added += 1;
            }
        }
    }
    added
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn public_maintenance_does_not_wait_for_compound_mutation_gate() {
        use futures::FutureExt;
        use lucidd::node_config::{NodeConfig, NodeConfigStore};
        use lucidd::public_guard::EphemeralPublicTransport;

        let identity = NodeIdentity::generate();
        let primary = Arc::new(
            Discovery::new_with_reachability(
                DiscoveryConfig {
                    identity: Some(identity.clone()),
                    ..Default::default()
                },
                ReachabilityConfig {
                    outbound_only: true,
                    ..Default::default()
                },
            )
            .unwrap(),
        );
        let registry = ModelRegistry::new(
            identity,
            Arc::new(PhaseNetDhtTransport::new(primary.clone())),
        );
        let config = NodeConfigStore::in_memory(NodeConfig::default());
        let transport = EphemeralPublicTransport::dedicated(*primary.local_peer_id());

        let mutation = config.lock_mutations().await;
        // Model a compound control mutation that may still roll back before
        // releasing its gate. Maintenance must not observe this intermediate
        // opt-in, nor keep the rest of its tick waiting for the lock.
        config.set_public_consume_enabled(true).unwrap();
        let mut continued = false;
        let result = async {
            let reconciled = try_reconcile_public_transport(&config, &transport, &registry).await;
            continued = true;
            reconciled
        }
        .now_or_never();
        assert_eq!(result, Some(false));
        assert!(continued);
        assert!(!transport.active().await);
        assert!(primary.is_active());
        config.set_public_consume_enabled(false).unwrap();
        drop(mutation);

        assert!(try_reconcile_public_transport(&config, &transport, &registry).await);
        assert!(!transport.active().await);
        config.set_public_consume_enabled(true).unwrap();
        assert!(try_reconcile_public_transport(&config, &transport, &registry).await);
        assert!(transport.active().await);
        config.set_public_consume_enabled(false).unwrap();
        assert!(try_reconcile_public_transport(&config, &transport, &registry).await);
        assert!(!transport.active().await);
        primary.shutdown().await;
    }

    #[tokio::test]
    async fn public_transport_mode_never_falls_back_to_persistent_primary() {
        let identity = NodeIdentity::generate();
        let primary = Arc::new(
            Discovery::new_with_reachability(
                DiscoveryConfig {
                    identity: Some(identity.clone()),
                    ..Default::default()
                },
                ReachabilityConfig {
                    outbound_only: true,
                    ..Default::default()
                },
            )
            .unwrap(),
        );
        for (tor, mode) in [
            (true, NodeMode::ConsumeOnly),
            (false, NodeMode::Infrastructure),
        ] {
            let controller =
                public_transport_for_node(false, tor, mode, primary.clone(), identity.clone());
            assert!(controller.reconcile(true).await.is_err());
            assert!(controller.acquire().await.is_err());
        }
        let controller = public_transport_for_node(
            false,
            false,
            NodeMode::Worker,
            primary.clone(),
            identity.clone(),
        );
        controller.reconcile(true).await.unwrap();
        assert_ne!(
            controller
                .acquire()
                .await
                .unwrap()
                .discovery
                .local_peer_id(),
            primary.local_peer_id()
        );
        controller.reconcile(false).await.unwrap();
        let gateway = public_transport_for_node(
            true,
            false,
            NodeMode::ConsumeOnly,
            primary.clone(),
            identity,
        );
        gateway.reconcile(true).await.unwrap();
        assert!(Arc::ptr_eq(
            &gateway.acquire().await.unwrap().discovery,
            &primary
        ));
        assert!(gateway.rotate().await.is_err());
        gateway.reconcile(false).await.unwrap();
        assert!(primary.is_active());
        primary.shutdown().await;
    }

    #[test]
    fn web_gateway_requires_explicit_consume_only_and_ephemeral_identity() {
        let mut cli = Cli::try_parse_from([
            "lucidd",
            "--web-gateway-listen",
            "127.0.0.1:8080",
            "--ephemeral-identity",
        ])
        .unwrap();
        for mode in [NodeMode::Auto, NodeMode::Worker, NodeMode::Infrastructure] {
            cli.mode = mode;
            assert!(validate_web_gateway_cli(&cli, false).is_err());
        }
        cli.mode = NodeMode::ConsumeOnly;
        assert!(validate_web_gateway_cli(&cli, false).is_ok());
        assert!(validate_web_gateway_cli(&cli, true).is_err());
        cli.ephemeral_identity = false;
        assert!(validate_web_gateway_cli(&cli, false).is_err());
    }

    #[test]
    fn native_consumer_cli_uses_explicit_private_control_and_outbound_mode() {
        let cli = Cli::try_parse_from([
            "lucidd",
            "--mode",
            "consume-only",
            "--outbound-only",
            "--control-token-file",
            "/tmp/lucid-private/control.token",
            "--bridge-token-file",
            "/tmp/lucid-private/custom-bridge.token",
        ])
        .expect("native consumer CLI contract");
        assert!(cli.outbound_only);
        assert_eq!(cli.mode, NodeMode::ConsumeOnly);
        assert_eq!(
            cli.control_token_file,
            Some(PathBuf::from("/tmp/lucid-private/control.token"))
        );
        assert_eq!(
            cli.bridge_token_file,
            Some(PathBuf::from("/tmp/lucid-private/custom-bridge.token"))
        );
        assert!(cli.listen_addresses.is_empty());
    }

    #[test]
    fn unauthenticated_http_bind_is_loopback_only() {
        assert!(validate_http_bind_addr("127.0.0.1:11434".parse().unwrap()).is_ok());
        assert!(validate_http_bind_addr("[::1]:11434".parse().unwrap()).is_ok());
        assert!(validate_http_bind_addr("0.0.0.0:11434".parse().unwrap()).is_err());
        assert!(validate_http_bind_addr("192.0.2.10:11434".parse().unwrap()).is_err());
    }

    #[test]
    fn llama_tensor_split_without_rpc_servers_fails_fast() {
        let cli = Cli::try_parse_from(["lucidd", "--llama-tensor-split", "30,70"])
            .expect("flag parses before semantic validation");
        let error = validate_llama_rpc_cli(&cli).unwrap_err();
        assert!(
            error.contains("--llama-tensor-split requires --llama-rpc-servers"),
            "{error}"
        );
    }

    #[test]
    fn llama_rpc_cli_rejects_non_loopback_and_malformed_offload_flags() {
        for args in [
            vec!["lucidd", "--llama-rpc-servers", "192.0.2.10:50052"],
            vec!["lucidd", "--llama-rpc-servers", "127.0.0.1:0"],
            vec![
                "lucidd",
                "--llama-rpc-servers",
                "127.0.0.1:50052",
                "--llama-tensor-split",
                "0,0",
            ],
        ] {
            let cli = Cli::try_parse_from(args.clone()).expect("flags parse");
            assert!(validate_llama_rpc_cli(&cli).is_err(), "{args:?}");
        }
    }

    #[test]
    fn llama_rpc_cli_accepts_loopback_rpc_with_or_without_split_and_no_offload() {
        for args in [
            vec!["lucidd"],
            vec![
                "lucidd",
                "--llama-rpc-servers",
                "127.0.0.1:50052,[::1]:50053",
            ],
            vec![
                "lucidd",
                "--llama-rpc-servers",
                "127.0.0.1:50052",
                "--llama-tensor-split",
                "30,70",
            ],
        ] {
            let cli = Cli::try_parse_from(args.clone()).expect("flags parse");
            assert!(validate_llama_rpc_cli(&cli).is_ok(), "{args:?}");
        }
    }

    #[test]
    fn llama_rpc_peers_and_shard_rpc_bridge_flags_fail_fast() {
        let peer = PeerId::random().to_string();
        let cli = Cli::try_parse_from([
            "lucidd",
            "--llama-rpc-peers",
            &peer,
            "--llama-tensor-split",
            "40,60",
        ])
        .expect("flags parse");
        assert_eq!(
            validate_llama_rpc_cli(&cli).expect("peers alone satisfy a tensor split"),
            vec![peer.parse::<PeerId>().unwrap()]
        );

        let other = PeerId::random().to_string();
        let both = format!("{peer},{other}");
        let cli = Cli::try_parse_from([
            "lucidd",
            "--llama-rpc-servers",
            "127.0.0.1:50052",
            "--llama-rpc-peers",
            &both,
        ])
        .expect("flags parse");
        assert_eq!(validate_llama_rpc_cli(&cli).unwrap().len(), 2);

        for args in [
            vec!["lucidd", "--llama-rpc-peers", "not-a-peer-id"],
            vec!["lucidd", "--llama-rpc-peers", &format!("{peer},{peer}")],
            vec![
                "lucidd",
                "--llama-rpc-peers",
                &peer,
                "--llama-rpc-servers",
                "198.51.100.7:50052",
            ],
            vec!["lucidd", "--shard-rpc-bridge-port", "0"],
        ] {
            let cli = Cli::try_parse_from(args.clone()).expect("flags parse");
            assert!(validate_llama_rpc_cli(&cli).is_err(), "{args:?}");
        }

        let cli = Cli::try_parse_from(["lucidd", "--shard-rpc-bridge-port", "50052"])
            .expect("flags parse");
        assert!(validate_llama_rpc_cli(&cli).unwrap().is_empty());
        assert_eq!(cli.shard_rpc_bridge_port, Some(50052));
        let cli = Cli::try_parse_from(["lucidd"]).expect("flags parse");
        assert_eq!(cli.shard_rpc_bridge_port, None, "bridge is off by default");
    }

    #[cfg(unix)]
    #[test]
    fn auto_managed_shard_rpc_fails_closed_without_the_pinned_runtime() {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        let dir = tempfile::tempdir().unwrap();
        let owner = std::fs::metadata(dir.path()).unwrap().uid();
        let node_cfg = lucidd::node_config::NodeConfig {
            cluster_enabled: true,
            ..Default::default()
        };

        // No llama-server runtime configured anywhere: nothing to run.
        let empty_rt = dir.path().join("empty-runtime");
        let cli = Cli::try_parse_from(["lucidd"]).expect("flags parse");
        let reason =
            managed_shard_rpc_config_with_runtime_dir(&cli, &node_cfg, owner, Some(&empty_rt))
                .unwrap_err();
        assert!(reason.contains("no llama-server runtime"), "{reason}");

        // A ggml-rpc-server beside llama-server that is not the pinned build
        // is never armed, even with cluster_enabled on.
        let llama_server = dir.path().join("llama-server");
        let rpc_server = dir.path().join("ggml-rpc-server");
        for path in [&llama_server, &rpc_server] {
            std::fs::write(path, b"#!/bin/sh\nexit 0\n").unwrap();
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let cli = Cli::try_parse_from([
            "lucidd",
            "--llama-server-binary",
            llama_server.to_str().unwrap(),
        ])
        .expect("flags parse");
        let reason = managed_shard_rpc_config(&cli, &node_cfg, owner).unwrap_err();
        assert!(reason.contains("not the pinned b13526"), "{reason}");

        // The trusted owner comes from the identity key.
        let identity = dir.path().join("identity.key");
        std::fs::write(&identity, b"key").unwrap();
        assert_eq!(node_owner_uid(&identity).unwrap(), owner);
    }

    #[test]
    fn mlx_platform_preflight_fails_before_paths_or_network_are_touched() {
        let cli = Cli::try_parse_from(["lucidd", "--worker", "mlx"])
            .expect("minimal MLX CLI must parse before semantic preflight");
        let error = prepare_mlx_startup(&cli, false).unwrap_err();
        assert_eq!(error, "MLX backend requires macOS on Apple Silicon");
    }

    const GOOD: &str = "/dns4/bootstrap.phasebased.net/tcp/4001/p2p/12D3KooWJwbyF4d4so1sqd1qsSF24dTDtc3DduLYX7v9VruBfpH7";

    #[test]
    fn validate_accepts_pinned_multiaddr() {
        // SEC-09: a well-formed multiaddr with /p2p/<id> is accepted.
        assert_eq!(validate_bootstrap_multiaddr(GOOD), Some(GOOD.to_string()));
        // Leading/trailing whitespace tolerated (TXT records often padded).
        assert_eq!(
            validate_bootstrap_multiaddr(&format!("  {GOOD}  ")),
            Some(GOOD.to_string())
        );
    }

    #[test]
    fn validate_rejects_missing_p2p_pin() {
        // SEC-09: multiaddr shape but no /p2p/<id> → rejected.
        assert_eq!(validate_bootstrap_multiaddr("/ip4/1.2.3.4/tcp/4001"), None);
        // /p2p present but empty value → rejected.
        assert_eq!(
            validate_bootstrap_multiaddr("/ip4/1.2.3.4/tcp/4001/p2p/"),
            None
        );
        // Not a multiaddr at all (no leading slash) → rejected.
        assert_eq!(validate_bootstrap_multiaddr("evil.example.com"), None);
        assert_eq!(validate_bootstrap_multiaddr(""), None);
        let second = "12D3KooWPFG2jjhoRd3bWdZnAwAEhBRJp7jNDE5KZQynxSkHKAQH";
        assert_eq!(
            validate_bootstrap_multiaddr(&format!("{GOOD}/p2p/{second}")),
            None,
            "multiple identity components are ambiguous"
        );
        assert_eq!(
            validate_bootstrap_multiaddr(&format!("{GOOD}/p2p-circuit")),
            None,
            "bootstrap addresses must terminate at the pinned peer"
        );
    }

    #[test]
    fn collect_caps_record_count() {
        // SEC-09: a synthetic set well over the cap keeps only `cap`.
        let many: Vec<String> = (0..1000).map(|_| GOOD.to_string()).collect();
        let (kept, truncated) = collect_valid_bootstrap_addrs(
            many.iter().map(|s| s.as_str()),
            MAX_BOOTSTRAP_ADDRS_PER_DOMAIN,
        );
        assert_eq!(kept.len(), MAX_BOOTSTRAP_ADDRS_PER_DOMAIN);
        assert!(truncated, "expected truncation flag set");
    }

    #[test]
    fn collect_filters_invalid_and_does_not_truncate_under_cap() {
        // SEC-09: invalid records dropped, valid kept, no false truncation.
        let inputs = vec![GOOD, "/ip4/1.2.3.4/tcp/4001", "garbage", GOOD];
        let (kept, truncated) =
            collect_valid_bootstrap_addrs(inputs, MAX_BOOTSTRAP_ADDRS_PER_DOMAIN);
        assert_eq!(kept.len(), 2);
        assert!(!truncated);
    }

    #[test]
    fn relay_target_requires_terminal_valid_peer_pin_and_derives_circuit_address() {
        let direct =
            "/dns4/relay.example/tcp/4001/p2p/12D3KooWJwbyF4d4so1sqd1qsSF24dTDtc3DduLYX7v9VruBfpH7";
        let (peer, reservation) = relay_reservation_target(direct).unwrap();
        assert_eq!(
            peer.to_string(),
            "12D3KooWJwbyF4d4so1sqd1qsSF24dTDtc3DduLYX7v9VruBfpH7"
        );
        assert_eq!(reservation, format!("{direct}/p2p-circuit"));

        assert!(relay_reservation_target("/ip4/127.0.0.1/tcp/4001").is_err());
        assert!(relay_reservation_target(&format!("{direct}/p2p-circuit")).is_err());
        assert!(relay_reservation_target("/ip4/127.0.0.1/tcp/4001/p2p/not-a-peer").is_err());
    }

    #[test]
    fn identity_sidecars_are_unique_per_identity_filename() {
        let first = identity_sidecar_path(
            std::path::Path::new("/tmp/node-a.key"),
            ".alias-replay-state-v1.json",
        );
        let second = identity_sidecar_path(
            std::path::Path::new("/tmp/node-b.key"),
            ".alias-replay-state-v1.json",
        );
        assert_eq!(
            first,
            std::path::Path::new("/tmp/node-a.key.alias-replay-state-v1.json")
        );
        assert_ne!(first, second);
    }

    #[test]
    fn cli_subcommands_parse_and_loopback_guard_enforces_localhost() {
        let probe = Cli::try_parse_from(["lucidd", "probe"]).unwrap();
        assert!(matches!(probe.command, Some(Command::Probe)));

        let models = Cli::try_parse_from(["lucidd", "models"]).unwrap();
        assert!(matches!(models.command, Some(Command::Models { .. })));

        let peers = Cli::try_parse_from(["lucidd", "peers"]).unwrap();
        assert!(matches!(peers.command, Some(Command::Peers { .. })));

        let invite = Cli::try_parse_from(["lucidd", "invite", "--ttl-seconds", "600"]).unwrap();
        assert!(matches!(
            invite.command,
            Some(Command::Invite {
                ttl_seconds: 600,
                ..
            })
        ));

        let join = Cli::try_parse_from(["lucidd", "join", "lucid://join/abc"]).unwrap();
        assert!(matches!(join.command, Some(Command::Join { .. })));

        assert!(validate_loopback_api_base("http://127.0.0.1:11435").is_ok());
        assert!(validate_loopback_api_base("http://localhost:11435/").is_ok());
        assert!(validate_loopback_api_base("http://example.com:11435").is_err());
        assert!(validate_loopback_api_base("https://127.0.0.1:11435").is_err());
    }

    #[test]
    fn pairing_cli_parses_spoken_and_mutual_flags() {
        let invite = Cli::try_parse_from(["lucidd", "invite", "--code", "--mutual"]).unwrap();
        assert!(matches!(
            invite.command,
            Some(Command::Invite {
                code: true,
                mutual: true,
                ..
            })
        ));
        let join = Cli::try_parse_from(["lucidd", "join", "742-coral-pine", "--one-way"]).unwrap();
        assert!(matches!(
            join.command,
            Some(Command::Join { one_way: true, .. })
        ));
        assert!(
            Cli::try_parse_from(["lucidd", "invite", "--code", "--ttl-seconds", "30"]).is_err()
        );
    }

    #[test]
    fn backfill_legacy_approved_sources_resolves_exact_and_latest_models() {
        // Only absolute paths are backfilled; `/tmp/...` is not absolute on Windows.
        let blobs = if cfg!(windows) {
            r"C:\tmp\ollama\blobs\"
        } else {
            "/tmp/ollama/blobs/"
        };
        let mut cfg = lucidd::node_config::NodeConfig {
            providing_enabled: true,
            approved_provide_models: vec!["qwen3-vl:8b".into(), "gemma3".into(), "missing".into()],
            ..Default::default()
        };
        let discovered = vec![
            lucidd::runtime_manager::DiscoveredLocalModel {
                name: "qwen3-vl:8b".into(),
                path: format!("{blobs}sha256-abc"),
                size_bytes: 5_000_000_000,
                source: "ollama".into(),
                quantization: None,
                fits_hardware: true,
                supports_vision: false,
                mmproj_path: None,
            },
            lucidd::runtime_manager::DiscoveredLocalModel {
                name: "gemma3:latest".into(),
                path: format!("{blobs}sha256-def"),
                size_bytes: 4_000_000_000,
                source: "ollama".into(),
                quantization: None,
                fits_hardware: true,
                supports_vision: false,
                mmproj_path: None,
            },
            lucidd::runtime_manager::DiscoveredLocalModel {
                name: "missing".into(),
                path: "relative/not-allowed.gguf".into(),
                size_bytes: 1_000,
                source: "local".into(),
                quantization: None,
                fits_hardware: true,
                supports_vision: false,
                mmproj_path: None,
            },
        ];

        let added = backfill_legacy_approved_sources(&mut cfg, &discovered);
        assert_eq!(added, 2);
        assert_eq!(cfg.approved_model_sources.len(), 2);
        assert_eq!(cfg.approved_model_sources[0].name, "qwen3-vl:8b");
        assert_eq!(
            cfg.approved_model_sources[0].path,
            PathBuf::from(format!("{blobs}sha256-abc"))
        );
        assert_eq!(cfg.approved_model_sources[1].name, "gemma3");
        // Idempotent on second call.
        assert_eq!(backfill_legacy_approved_sources(&mut cfg, &discovered), 0);
    }

    #[test]
    fn resolve_effective_rpc_offload_uses_node_config_only_when_cluster_enabled_and_cli_unset() {
        let peer_a = PeerId::random();
        let peer_b = PeerId::random();
        let cli = Cli::try_parse_from(["lucidd"]).unwrap();

        // Disabled cluster_enabled keeps local-only mode even with saved peers.
        let mut cfg = lucidd::node_config::NodeConfig {
            cluster_enabled: false,
            cluster_rpc_peers: vec![peer_a.to_string(), peer_b.to_string()],
            cluster_tensor_split: Some("10,10,80".into()),
            ..Default::default()
        };
        let (peers, split) =
            resolve_effective_rpc_offload(&cli, &cfg, Some(WorkerChoice::LlamaCpp)).unwrap();
        assert!(peers.is_empty());
        assert!(split.is_none());

        // Enabled cluster_enabled activates persisted peers + split for llama-cpp.
        cfg.cluster_enabled = true;
        let (peers, split) =
            resolve_effective_rpc_offload(&cli, &cfg, Some(WorkerChoice::LlamaCpp)).unwrap();
        assert_eq!(peers, vec![peer_a, peer_b]);
        assert_eq!(split.as_deref(), Some("10,10,80"));

        // Explicit CLI flag overrides node.toml.
        let peer_c = PeerId::random();
        let cli_override = Cli::try_parse_from([
            "lucidd",
            "--llama-rpc-peers",
            &peer_c.to_string(),
            "--llama-tensor-split",
            "20,80",
        ])
        .unwrap();
        let (peers, split) =
            resolve_effective_rpc_offload(&cli_override, &cfg, Some(WorkerChoice::LlamaCpp))
                .unwrap();
        assert_eq!(peers, vec![peer_c]);
        assert_eq!(split.as_deref(), Some("20,80"));
    }

    #[test]
    fn identity_instance_lock_prevents_concurrent_daemons() {
        let dir = tempfile::tempdir().unwrap();
        let id_path = dir.path().join("identity.key");
        let pid_path = identity_sidecar_path(&id_path, ".pid");
        let first = acquire_identity_instance_lock(&id_path).expect("first lock succeeds");
        let recorded_pid =
            std::fs::read_to_string(&pid_path).expect("pid sidecar written while locked");
        assert_eq!(recorded_pid.trim(), std::process::id().to_string());
        let second = acquire_identity_instance_lock(&id_path)
            .expect_err("second concurrent lock on same identity must fail");
        assert!(second.contains("already running"), "{second}");
        drop(first);
        assert!(!pid_path.exists(), "pid sidecar removed on drop");
        let third = acquire_identity_instance_lock(&id_path)
            .expect("lock succeeds again after first holder drops");
        drop(third);
    }

    #[test]
    fn relay_circuit_matching_and_backoff_stay_bounded() {
        let relay_a = PeerId::random();
        let relay_b = PeerId::random();
        let circuit_a: Multiaddr = format!("/ip4/198.51.100.10/tcp/4001/p2p/{relay_a}/p2p-circuit")
            .parse()
            .unwrap();
        let direct: Multiaddr = "/ip4/127.0.0.1/tcp/4001".parse().unwrap();

        assert!(has_active_relay_circuit(
            &[direct.clone(), circuit_a.clone()],
            &relay_a
        ));
        assert!(!has_active_relay_circuit(&[direct, circuit_a], &relay_b));

        let b1 = next_relay_backoff(1, &relay_a);
        let b2 = next_relay_backoff(2, &relay_a);
        let b3 = next_relay_backoff(3, &relay_a);
        let b10 = next_relay_backoff(10, &relay_a);
        assert!(b1 >= RELAY_RESERVE_MIN_BACKOFF);
        assert!(b2 > b1);
        assert!(b3 > b2);
        assert!(b10 <= RELAY_RESERVE_MAX_BACKOFF + std::time::Duration::from_secs(4));
    }

    #[test]
    fn tor_socks5_cli_validation_is_fail_closed() {
        let peer = PeerId::random();
        let onion = format!(
            "/onion3/vww6ybal4bd7szmgncyruucpgfkqahzddi37ktceo3ah7ngmcopnpyyd:4001/p2p/{peer}"
        );

        // Valid loopback proxy + v3 onion bootstrap peer passes.
        let valid = Cli::try_parse_from([
            "lucidd",
            "--tor-socks5",
            "127.0.0.1:9050",
            "--bootstrap-peer",
            &onion,
        ])
        .unwrap();
        let cfg = validate_tor_socks5_cli(&valid, None).unwrap().unwrap();
        assert_eq!(cfg.proxy_addr.to_string(), "127.0.0.1:9050");
        assert!(cfg.isolate_socks_auth);

        // Env fallback also activates Tor mode cleanly.
        let env_cli = Cli::try_parse_from(["lucidd", "--bootstrap-peer", &onion]).unwrap();
        let env_cfg = validate_tor_socks5_cli(&env_cli, Some("127.0.0.1:9150"))
            .unwrap()
            .unwrap();
        assert_eq!(env_cfg.proxy_addr.to_string(), "127.0.0.1:9150");

        // Empty env value disables Tor mode cleanly.
        let empty = Cli::try_parse_from(["lucidd", "--tor-socks5", ""]).unwrap();
        assert!(validate_tor_socks5_cli(&empty, None).unwrap().is_none());

        // Non-loopback proxy rejected.
        let non_loopback =
            Cli::try_parse_from(["lucidd", "--tor-socks5", "192.168.1.10:9050"]).unwrap();
        assert!(validate_tor_socks5_cli(&non_loopback, None).is_err());

        // Worker / infrastructure / listen / DNS / content-serving rejected.
        for bad_args in [
            vec![
                "lucidd",
                "--tor-socks5",
                "127.0.0.1:9050",
                "--mode",
                "worker",
            ],
            vec![
                "lucidd",
                "--tor-socks5",
                "127.0.0.1:9050",
                "--mode",
                "infrastructure",
            ],
            vec![
                "lucidd",
                "--tor-socks5",
                "127.0.0.1:9050",
                "--worker",
                "echo",
            ],
            vec![
                "lucidd",
                "--tor-socks5",
                "127.0.0.1:9050",
                "--listen-address",
                "/ip4/127.0.0.1/tcp/4001",
            ],
            vec![
                "lucidd",
                "--tor-socks5",
                "127.0.0.1:9050",
                "--bootstrap-dns",
                "bootstrap.phasebased.net",
            ],
            vec![
                "lucidd",
                "--tor-socks5",
                "127.0.0.1:9050",
                "--serve-model-content",
            ],
            vec![
                "lucidd",
                "--tor-socks5",
                "127.0.0.1:9050",
                "--bootstrap-peer",
                "/ip4/192.168.1.5/tcp/4001",
            ],
            vec![
                "lucidd",
                "--tor-socks5",
                "127.0.0.1:9050",
                "--relay-peer",
                "/ip4/1.1.1.1/udp/4001/quic-v1",
            ],
            vec![
                "lucidd",
                "--tor-socks5",
                "127.0.0.1:9050",
                "--wasm-config",
                "/tmp/plasm.json",
            ],
            vec![
                "lucidd",
                "--tor-socks5",
                "127.0.0.1:9050",
                "--wasm-artifacts",
                "/tmp/artifacts",
            ],
        ] {
            let cli = Cli::try_parse_from(&bad_args).unwrap();
            assert!(
                validate_tor_socks5_cli(&cli, None).is_err(),
                "expected failure for {bad_args:?}"
            );
        }
    }

    #[test]
    fn local_wasm_cli_is_disabled_by_default_and_fails_closed() {
        let default_cli = Cli::try_parse_from(["lucidd"]).unwrap();
        assert!(
            validate_local_wasm_cli(&default_cli, NodeMode::ConsumeOnly, false)
                .unwrap()
                .is_none()
        );

        let only_cfg = Cli::try_parse_from(["lucidd", "--wasm-config", "/tmp/p.json"]).unwrap();
        assert!(validate_local_wasm_cli(&only_cfg, NodeMode::ConsumeOnly, false).is_err());

        let only_art =
            Cli::try_parse_from(["lucidd", "--wasm-artifacts", "/tmp/artifacts"]).unwrap();
        assert!(validate_local_wasm_cli(&only_art, NodeMode::ConsumeOnly, false).is_err());

        let both = Cli::try_parse_from([
            "lucidd",
            "--wasm-config",
            "/tmp/p.json",
            "--wasm-artifacts",
            "/tmp/artifacts",
        ])
        .unwrap();
        assert!(validate_local_wasm_cli(&both, NodeMode::Infrastructure, false).is_err());
        assert!(validate_local_wasm_cli(&both, NodeMode::ConsumeOnly, true).is_err());
        // Independently allowed in ConsumeOnly (no local LLM) as well as Worker mode.
        assert!(validate_local_wasm_cli(&both, NodeMode::ConsumeOnly, false)
            .unwrap()
            .is_some());
        assert!(validate_local_wasm_cli(&both, NodeMode::Worker, false)
            .unwrap()
            .is_some());
    }

    #[test]
    fn reconcile_relay_targets_recovers_from_empty_dns_caches_outages_and_rotates() {
        let peer_static = PeerId::random();
        let peer_a = PeerId::random();
        let peer_b = PeerId::random();
        let static_raw = format!("/ip4/198.51.100.1/tcp/4001/p2p/{peer_static}");
        let dns_a = format!("/ip4/198.51.100.2/tcp/4001/p2p/{peer_a}");
        let dns_b = format!("/ip4/198.51.100.3/tcp/4001/p2p/{peer_b}");

        let static_target = relay_reservation_target(&static_raw).unwrap();

        // 1. Offline cold start: empty DNS yields empty dynamic list.
        let (merged, cached) = reconcile_relay_targets(&[], &[], &[], 8);
        assert!(merged.is_empty());
        assert!(cached.is_empty());

        // 2. Connectivity returns: DNS discovers relay A.
        let (merged, cached) = reconcile_relay_targets(
            std::slice::from_ref(&static_target),
            &cached,
            std::slice::from_ref(&dns_a),
            8,
        );
        assert_eq!(merged.len(), 2);
        assert_eq!(merged[0].0, peer_static);
        assert_eq!(merged[1].0, peer_a);
        assert_eq!(cached.len(), 1);
        assert_eq!(cached[0].0, peer_a);

        // 3. Transient empty DNS refresh preserves cached relay A.
        let (merged, cached) =
            reconcile_relay_targets(std::slice::from_ref(&static_target), &cached, &[], 8);
        assert_eq!(merged.len(), 2);
        assert_eq!(merged[1].0, peer_a);
        assert_eq!(cached.len(), 1);

        // 4. DNS rotation replaces relay A with relay B while preserving static target.
        let (merged, cached) =
            reconcile_relay_targets(std::slice::from_ref(&static_target), &cached, &[dns_b], 8);
        assert_eq!(merged.len(), 2);
        assert_eq!(merged[0].0, peer_static);
        assert_eq!(merged[1].0, peer_b);
        assert_eq!(cached.len(), 1);
        assert_eq!(cached[0].0, peer_b);

        // 5. Default CLI leaves public rendezvous registration and infrastructure init_identity OFF.
        let default_cli = Cli::try_parse_from(["lucidd"]).unwrap();
        assert!(!default_cli.register_public_rendezvous);
        assert!(!default_cli.init_identity);

        let init_cmd = Cli::try_parse_from(["lucidd", "init-identity"]).unwrap();
        assert!(matches!(init_cmd.command, Some(Command::InitIdentity)));
    }

    /// Round-9 regression: with `--model-dir` set, admin-approved per-model
    /// sources still import at startup, while `node.toml` `model_dirs` are not
    /// crawled (they can hold models the admin never approved).
    #[tokio::test]
    async fn startup_import_includes_approved_sources_when_model_dir_is_set() {
        use lucidd::node_config::{ApprovedModelSource, NodeConfig};

        let temp = tempfile::tempdir().unwrap();
        let cli_dir = temp.path().join("cli-model-dir");
        std::fs::create_dir_all(&cli_dir).unwrap();
        let unapproved_dir = temp.path().join("node-config-model-dir");
        std::fs::create_dir_all(&unapproved_dir).unwrap();
        std::fs::write(
            unapproved_dir.join("unapproved-tiny.gguf"),
            b"GGUF   unapproved",
        )
        .unwrap();
        let approved_dir = temp.path().join("approved-folder");
        std::fs::create_dir_all(&approved_dir).unwrap();
        let approved_path = approved_dir.join("approved-tiny.gguf");
        std::fs::write(&approved_path, b"GGUF   approved").unwrap();

        let mut cfg = NodeConfig::default();
        cfg.model_dirs.push(unapproved_dir);
        cfg.approved_model_sources.push(ApprovedModelSource {
            name: "approved-tiny".to_string(),
            path: approved_path,
            source: "model-folder".to_string(),
            mmproj_path: None,
        });

        let (scan_dirs, approved_sources) = startup_import_sources(Some(&cli_dir), &cfg);
        assert_eq!(scan_dirs, vec![cli_dir.clone()]);
        assert_eq!(approved_sources.len(), 1);
        assert_eq!(approved_sources[0].name, "approved-tiny");

        let artifact_dir = temp.path().join("artifacts");
        let verified_dir = artifact_dir.join("verified-models");
        std::fs::create_dir_all(&verified_dir).unwrap();
        let store = Arc::new(ArtifactStore::new(artifact_dir).unwrap());
        let identity = NodeIdentity::generate();
        let discovery = Arc::new(
            Discovery::new(DiscoveryConfig {
                identity: Some(identity.clone()),
                ..DiscoveryConfig::default()
            })
            .unwrap(),
        );
        let transport = Arc::new(PhaseNetDhtTransport::new(discovery.clone()));
        let registry = Arc::new(ModelRegistry::new(identity, transport));

        // The startup hydration imports every approved source even though the
        // folder scan is limited to `--model-dir`.
        for approved in &approved_sources {
            let parent = approved
                .path
                .parent()
                .expect("approved source has a parent directory")
                .to_path_buf();
            registry
                .import_verified_gguf_file(
                    store.clone(),
                    parent,
                    approved.path.clone(),
                    approved.mmproj_path.clone(),
                    verified_dir.clone(),
                    &approved.name,
                    8192,
                    1,
                    "llama.cpp",
                    true,
                )
                .await
                .unwrap();
        }

        let models = registry.local_models_async().await;
        let names: Vec<&str> = models.iter().map(|c| c.model_id.as_str()).collect();
        assert!(
            names.contains(&"approved-tiny"),
            "approved source outside --model-dir must import: {names:?}"
        );
        assert!(
            !names.contains(&"unapproved-tiny"),
            "unapproved node.toml model_dir must not be scanned: {names:?}"
        );
    }
}
